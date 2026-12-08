//! Source-neutral importer contracts.
//!
//! [`Importer`] is the asynchronous implementation contract and
//! [`HostedImporter`] pairs it with host-owned authority. [`SourceConnector`],
//! [`Decoder`], and [`GraphMapper`] keep effects separate from pure parsing and
//! graph projection, while [`Loader`] remains as a compatibility contract for
//! the original Obsidian, tvix, and generated graph adapters.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    hash::{Hash, Hasher},
    path::PathBuf,
    pin::Pin,
};

use parking_lot::Mutex;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use vault_data::VaultGraph;

pub mod identity;
pub mod testing;

/// Discovery-schema version understood by this release.
///
/// Version 2 introduces the unified identity contract: every importer
/// declares [`ImporterSchema::source_kind`] and every node ID is exactly
/// `{source_kind}:{source_id}:{local}` (see [`identity`]). Version 1 schemas
/// are rejected.
pub const DISCOVERY_SCHEMA_VERSION: u32 = 2;
/// Descriptor fields are intentionally bounded so a future package-control
/// plane cannot turn schema validation into an allocation attack.
pub const MAX_DISCOVERY_FIELDS: usize = 128;
/// One imported snapshot may retain at most this many bytes of indexed values.
pub const MAX_SEARCH_DOCUMENT_BYTES: usize = 512 * 1024 * 1024;

/// Logical value type emitted into a discovery document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryFieldType {
    Text,
    Keyword,
    KeywordList,
    Number,
    Boolean,
    Date,
    Url,
}

impl DiscoveryFieldType {
    /// Stable wire name used by package manifests and protobuf fact rows.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Keyword => "keyword",
            Self::KeywordList => "keyword_list",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::Url => "url",
        }
    }
}

/// One named field in an importer's source-neutral discovery contract.
///
/// Unknown source attributes may still be retained in `NodeMeta.frontmatter`,
/// but they are neither indexed nor faceted until the importer explicitly
/// declares them here and emits a matching [`SearchDocument`] value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryField {
    pub key: String,
    pub field_type: DiscoveryFieldType,
    pub required: bool,
    pub searchable: bool,
    pub facetable: bool,
    #[serde(default)]
    pub snippet: bool,
    #[serde(default = "default_search_boost")]
    pub boost: u16,
    #[serde(default)]
    pub default_value: Option<serde_json::Value>,
    #[serde(default)]
    pub sensitive: bool,
}

const fn default_search_boost() -> u16 {
    1
}

impl DiscoveryField {
    pub fn new(key: impl Into<String>, field_type: DiscoveryFieldType, required: bool) -> Self {
        Self {
            key: key.into(),
            field_type,
            required,
            searchable: false,
            facetable: false,
            snippet: false,
            boost: 1,
            default_value: None,
            sensitive: false,
        }
    }

    pub fn searchable(mut self, boost: u16) -> Self {
        self.searchable = true;
        self.boost = boost;
        self
    }

    pub fn facetable(mut self) -> Self {
        self.facetable = true;
        self
    }

    pub fn snippet(mut self) -> Self {
        self.snippet = true;
        self
    }

    pub fn with_default(mut self, value: impl Into<serde_json::Value>) -> Self {
        self.default_value = Some(value.into());
        self
    }

    /// Validate one emitted JSON value against this field's discovery type.
    /// Projection engines call this before publication so errors name the
    /// package field at the boundary that produced the bad value.
    pub fn validate_value(&self, value: &serde_json::Value) -> Result<(), String> {
        validate_field_value(self, value)
    }
}

/// Semantics of the canonical edges produced by one importer.
///
/// The `key` is declaration-only metadata — nothing consumes it at runtime.
/// Importers converge on this conventional vocabulary:
///
/// | key | meaning |
/// |---|---|
/// | `wikilink` | Obsidian `[[wikilink]]` from source note to target note |
/// | `declared` | edge declared by the source artifact itself (tvix Nix graph, Pest capture map) |
/// | `generated` | edge produced algorithmically by the graph generator |
/// | `relationship` | typed relationship between concepts (OKF links, provenance references) |
/// | `owner_reference` | Kubernetes `ownerReference` from owner to dependent |
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeTypeSchema {
    pub key: String,
    pub directed: bool,
    #[serde(default)]
    pub description: Option<String>,
}

impl EdgeTypeSchema {
    pub fn directed(key: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            directed: true,
            description: Some(description.into()),
        }
    }
}

/// Source-content operations available after graph materialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ContentSchema {
    pub readable: bool,
    pub writable: bool,
    #[serde(default)]
    pub media_types: Vec<String>,
}

/// Application-wide tag path contract. Every importer must publish this
/// alongside its required `tags` field so clients can build one consistent
/// hierarchical navigator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagHierarchySchema {
    pub separator: char,
}

impl TagHierarchySchema {
    pub const fn slash() -> Self {
        Self { separator: '/' }
    }
}

/// One rule in the declarative link-extraction grammar: a YAML frontmatter
/// path whose string values are candidate references to other concepts in
/// the bundle (or relative paths that resolve against the source concept's
/// id). The path is dot-delimited; segments ending in `[*]` iterate over
/// the field as a YAML sequence; non-array segments recurse into YAML
/// mappings by key. Every leaf string is collected and routed through the
/// importer's link resolver (which decides whether the value resolves to
/// another concept in the bundle and, if so, emits an edge of `kind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRule {
    /// Dotted YAML path. Sequence iteration uses `[*]`; nested maps
    /// recurse by key. Examples:
    /// - `sources[*].resource` — every entry's `resource` field under `sources:`
    /// - `executor.resource` — single value at `executor.resource`
    /// - `resource` — single scalar at the top level
    pub path: String,
    /// Declared edge kind; must match a key in [`ImporterSchema::edge_types`].
    pub kind: String,
}

/// Versioned, mandatory output/discovery schema for an importer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImporterSchema {
    pub schema_version: u32,
    /// The lowercase [`SourceKind`] identifier of the importer that owns this
    /// schema. Every node ID in the import must be exactly
    /// `{source_kind}:{source_id}:{local}` (see [`identity`]).
    pub source_kind: String,
    #[serde(default)]
    pub input_media_types: Vec<String>,
    pub tag_hierarchy: TagHierarchySchema,
    pub fields: Vec<DiscoveryField>,
    pub edge_types: Vec<EdgeTypeSchema>,
    pub content: ContentSchema,
    /// Declarative link-extraction grammar. Each rule names a YAML
    /// frontmatter path whose string values are candidate references to
    /// other concepts in this bundle (or relative paths that resolve to
    /// them). The grammar is consumed by importers that expose frontmatter
    /// (e.g. OKF's §6.2 path-valued fields); importers that don't use
    /// frontmatter leave this empty and emit edges through their own
    /// dedicated paths.
    #[serde(default)]
    pub link_rules: Vec<LinkRule>,
 }

impl ImporterSchema {
    pub fn new(
        source_kind: impl Into<String>,
        fields: Vec<DiscoveryField>,
        edge_types: Vec<EdgeTypeSchema>,
        tag_hierarchy: TagHierarchySchema,
    ) -> Self {
        Self {
            schema_version: DISCOVERY_SCHEMA_VERSION,
            source_kind: source_kind.into(),
            input_media_types: Vec::new(),
            tag_hierarchy,
            fields,
            edge_types,
            content: ContentSchema::default(),
            link_rules: Vec::new(),
        }
    }

    pub fn with_input_media_types(
        mut self,
        media_types: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.input_media_types = media_types.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_content(mut self, content: ContentSchema) -> Self {
        self.content = content;
        self
    }

    pub fn with_link_rules(
        mut self,
        rules: impl IntoIterator<Item = LinkRule>,
    ) -> Self {
        self.link_rules = rules.into_iter().collect();
        self
    }

    pub fn field(&self, key: &str) -> Option<&DiscoveryField> {
        self.fields.iter().find(|field| field.key == key)
    }

    pub fn searchable_fields(&self) -> impl Iterator<Item = &DiscoveryField> {
        self.fields.iter().filter(|field| field.searchable)
    }

    pub fn facetable_fields(&self) -> impl Iterator<Item = &DiscoveryField> {
        self.fields.iter().filter(|field| field.facetable)
    }

    pub fn validate(&self) -> Result<(), ImportError> {
        if self.schema_version != DISCOVERY_SCHEMA_VERSION {
            return Err(invalid_descriptor(format!(
                "unsupported discovery schema version {}; supported version is {}",
                self.schema_version, DISCOVERY_SCHEMA_VERSION
            )));
        }
        if let Err(message) = identity::validate_source_kind(&self.source_kind) {
            return Err(invalid_descriptor(message));
        }
        // A discovery schema's `source_kind` is a node-ID identity prefix, not a
        // CLI-constructible source. Package engines (tvix) publish an identity
        // prefix without a `SourceKind` variant, so accept those in addition to
        // the CLI kinds. ("httpjson" is still a `SourceKind`, so it is covered
        // by `all()`.)
        if !SourceKind::all().contains(&self.source_kind.as_str())
            && !ENGINE_SOURCE_KINDS.contains(&self.source_kind.as_str())
        {
            return Err(invalid_descriptor(format!(
                "source_kind {:?} must be a SourceKind or package-engine identifier (one of {}, {})",
                self.source_kind,
                SourceKind::all().join(", "),
                ENGINE_SOURCE_KINDS.join(", ")
            )));
        }
        if self.fields.is_empty() || self.fields.len() > MAX_DISCOVERY_FIELDS {
            return Err(invalid_descriptor(format!(
                "discovery schema must declare between 1 and {MAX_DISCOVERY_FIELDS} fields"
            )));
        }
        if self.tag_hierarchy.separator != '/' {
            return Err(invalid_descriptor(format!(
                "tag hierarchy separator must be the application-wide '/' delimiter, got {:?}",
                self.tag_hierarchy.separator
            )));
        }

        let mut keys = HashSet::with_capacity(self.fields.len());
        for field in &self.fields {
            if !valid_schema_key(&field.key) {
                return Err(invalid_descriptor(format!(
                    "invalid discovery field key {:?}",
                    field.key
                )));
            }
            if !keys.insert(field.key.as_str()) {
                return Err(invalid_descriptor(format!(
                    "duplicate discovery field key {:?}",
                    field.key
                )));
            }
            if field.searchable && field.boost == 0 {
                return Err(invalid_descriptor(format!(
                    "searchable field {:?} must have a non-zero boost",
                    field.key
                )));
            }
            if field.boost > 100 {
                return Err(invalid_descriptor(format!(
                    "field {:?} boost {} exceeds 100",
                    field.key, field.boost
                )));
            }
            if field.snippet && (!field.searchable || field.field_type != DiscoveryFieldType::Text)
            {
                return Err(invalid_descriptor(format!(
                    "snippet field {:?} must be searchable text",
                    field.key
                )));
            }
            if field.facetable && field.field_type == DiscoveryFieldType::Text {
                return Err(invalid_descriptor(format!(
                    "free-text field {:?} cannot be facetable",
                    field.key
                )));
            }
            if field.sensitive
                && (field.required
                    || field.searchable
                    || field.facetable
                    || field.snippet
                    || field.default_value.is_some())
            {
                return Err(invalid_descriptor(format!(
                    "sensitive field {:?} cannot be required, defaulted, indexed, faceted, or snippet-capable",
                    field.key
                )));
            }
            if let Some(value) = &field.default_value {
                validate_field_value(field, value).map_err(|message| {
                    invalid_descriptor(format!(
                        "default for field {:?} is invalid: {message}",
                        field.key
                    ))
                })?;
            }
        }

        // These fields are the source-neutral discovery surface every host
        // may rely on. Tags are also a mandatory facet so clients can build
        // bulk navigation and filters without issuing one request per node.
        for (key, expected_type) in [
            ("id", DiscoveryFieldType::Keyword),
            ("title", DiscoveryFieldType::Text),
            ("tags", DiscoveryFieldType::KeywordList),
        ] {
            let Some(field) = self.field(key) else {
                return Err(invalid_descriptor(format!(
                    "discovery schema must declare required field {key:?}"
                )));
            };
            let missing_required_facet = key == "tags" && !field.facetable;
            if !field.required
                || !field.searchable
                || field.field_type != expected_type
                || field.default_value.is_some()
                || missing_required_facet
            {
                let facet_requirement = if key == "tags" { ", facetable" } else { "" };
                return Err(invalid_descriptor(format!(
                    "field {key:?} must be required, searchable{facet_requirement}, typed {expected_type:?}, and have no default"
                )));
            }
        }

        if self.edge_types.is_empty() {
            return Err(invalid_descriptor(
                "discovery schema must declare at least one edge type".into(),
            ));
        }
        let mut edge_keys = HashSet::with_capacity(self.edge_types.len());
        for edge in &self.edge_types {
            if !valid_schema_key(&edge.key) || !edge_keys.insert(edge.key.as_str()) {
                return Err(invalid_descriptor(format!(
                    "edge type keys must be valid and unique: {:?}",
                    edge.key
                )));
            }
        }
        if !self.link_rules.is_empty() {
            for rule in &self.link_rules {
                if rule.path.trim().is_empty() {
                    return Err(invalid_descriptor(
                        "link rule path must be a non-empty dotted YAML path".to_string(),
                    ));
                }
                if !edge_keys.contains(rule.kind.as_str()) {
                    return Err(invalid_descriptor(format!(
                        "link rule {:?} references undeclared edge type {:?}; declare it in edge_types",
                        rule.path, rule.kind
                    )));
                }
            }
        }
        if self.content.writable && !self.content.readable {
            return Err(invalid_descriptor(
                "writable content must also be readable".into(),
            ));
        }
        if (self.content.readable || self.content.writable) && self.content.media_types.is_empty() {
            return Err(invalid_descriptor(
                "readable or writable content must declare at least one media type".into(),
            ));
        }
        validate_media_types(&self.input_media_types)?;
        validate_media_types(&self.content.media_types)?;
        Ok(())
    }

    /// Validate the searchable projection emitted for one completed import.
    pub fn validate_result(&self, result: &LoadResult) -> Result<(), ImportError> {
        self.validate_output(&result.graph, &result.search_documents)
    }

    /// Validate a graph and its searchable projection without cloning either.
    pub fn validate_output(
        &self,
        graph: &VaultGraph,
        search_documents: &[SearchDocument],
    ) -> Result<(), ImportError> {
        self.validate()?;
        if search_documents.len() != graph.nodes.len() {
            return Err(ImportError::Map {
                message: format!(
                    "importer emitted {} search documents for {} graph nodes",
                    search_documents.len(),
                    graph.nodes.len()
                ),
            });
        }

        let fields: HashMap<&str, &DiscoveryField> = self
            .fields
            .iter()
            .map(|field| (field.key.as_str(), field))
            .collect();
        let mut seen = HashSet::with_capacity(search_documents.len());
        let mut total_bytes = 0usize;
        for document in search_documents {
            let Some(node) = graph.nodes.get(&document.node_id) else {
                return Err(ImportError::Map {
                    message: format!(
                        "search document references unknown node {:?}",
                        document.node_id
                    ),
                });
            };
            if !seen.insert(document.node_id.as_str()) {
                return Err(ImportError::Map {
                    message: format!("duplicate search document for node {:?}", document.node_id),
                });
            }
            for key in document.fields.keys() {
                let Some(field) = fields.get(key.as_str()) else {
                    return Err(ImportError::Map {
                        message: format!(
                            "search document for {:?} emitted undeclared field {:?}",
                            document.node_id, key
                        ),
                    });
                };
                if field.sensitive {
                    return Err(ImportError::Map {
                        message: format!(
                            "search document for {:?} emitted sensitive field {:?}",
                            document.node_id, key
                        ),
                    });
                }
            }
            for field in &self.fields {
                let value = document
                    .fields
                    .get(&field.key)
                    .or(field.default_value.as_ref());
                if field.required && value.is_none() {
                    return Err(ImportError::Map {
                        message: format!(
                            "search document for {:?} is missing required field {:?}",
                            document.node_id, field.key
                        ),
                    });
                }
                if let Some(value) = value {
                    validate_field_value(field, value).map_err(|message| ImportError::Map {
                        message: format!(
                            "search document for {:?} has invalid field {:?}: {message}",
                            document.node_id, field.key
                        ),
                    })?;
                    total_bytes = total_bytes.saturating_add(json_value_bytes(value));
                    if total_bytes > MAX_SEARCH_DOCUMENT_BYTES {
                        return Err(ImportError::Map {
                            message: format!(
                                "search document values exceed {MAX_SEARCH_DOCUMENT_BYTES} bytes"
                            ),
                        });
                    }
                }
            }
            let indexed_id = document
                .fields
                .get("id")
                .and_then(serde_json::Value::as_str)
                .expect("validated core id field");
            if indexed_id != document.node_id {
                return Err(ImportError::Map {
                    message: format!(
                        "search document for {:?} indexes mismatched id {:?}",
                        document.node_id, indexed_id
                    ),
                });
            }
            let indexed_title = document
                .fields
                .get("title")
                .and_then(serde_json::Value::as_str)
                .expect("validated core title field");
            if indexed_title.trim().is_empty() || indexed_title != node.meta.title {
                return Err(ImportError::Map {
                    message: format!(
                        "search document for {:?} must index its canonical non-empty title",
                        document.node_id
                    ),
                });
            }
            let indexed_tags = document
                .fields
                .get("tags")
                .and_then(serde_json::Value::as_array)
                .expect("validated core tags field");
            for tag in indexed_tags.iter().filter_map(serde_json::Value::as_str) {
                validate_tag_path(tag, self.tag_hierarchy.separator).map_err(|message| {
                    ImportError::Map {
                        message: format!(
                            "search document for {:?} has invalid tag {tag:?}: {message}",
                            document.node_id
                        ),
                    }
                })?;
            }
            if indexed_tags.len() != node.meta.tags.len()
                || indexed_tags
                    .iter()
                    .zip(&node.meta.tags)
                    .any(|(indexed, canonical)| indexed.as_str() != Some(canonical.as_str()))
            {
                return Err(ImportError::Map {
                    message: format!(
                        "search document for {:?} must index its canonical tags",
                        document.node_id
                    ),
                });
            }
        }

        for node in graph.nodes.values() {
            // The shared namespace-ambiguity rule: every source_id must be a
            // safe single namespace segment (`[a-z0-9._-]{1,128}`, no `:`).
            if let Err(message) = identity::validate_source_id(&node.meta.source_id) {
                return Err(ImportError::Map {
                    message: format!("node {:?} has an invalid source_id: {message}", node.id),
                });
            }
            // Namespace conformance: every node ID is exactly
            // `{source_kind}:{source_id}:{local}` with a valid local part.
            let prefix = format!("{}:{}:", self.source_kind, node.meta.source_id);
            let Some(local) = node.id.strip_prefix(&prefix) else {
                return Err(ImportError::Map {
                    message: format!(
                        "node {:?} does not start with its namespace prefix {prefix:?}",
                        node.id
                    ),
                });
            };
            if let Err(message) = identity::validate_local_id(local) {
                return Err(ImportError::Map {
                    message: format!("node {:?} has an invalid local id: {message}", node.id),
                });
            }
            if node.meta.content_readable && !self.content.readable {
                return Err(ImportError::Map {
                    message: format!(
                        "node {:?} advertises readable content outside its schema",
                        node.id
                    ),
                });
            }
            if node.meta.content_writable && !self.content.writable {
                return Err(ImportError::Map {
                    message: format!(
                        "node {:?} advertises writable content outside its schema",
                        node.id
                    ),
                });
            }
        }

        // Every edge endpoint must resolve to a node in this import: dangling
        // wikilink/reference resolution can never reach publication.
        for (index, edge) in graph.edges.iter().enumerate() {
            if !graph.nodes.contains_key(&edge.source) || !graph.nodes.contains_key(&edge.target)
            {
                return Err(ImportError::Map {
                    message: format!(
                        "edge {index} has a missing endpoint: {:?} -> {:?}",
                        edge.source, edge.target
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Searchable/facetable values emitted for one graph node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchDocument {
    pub node_id: String,
    pub fields: BTreeMap<String, serde_json::Value>,
}

impl SearchDocument {
    pub fn new(node_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            fields: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) {
        self.fields.insert(key.into(), value.into());
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.insert(key, value);
        self
    }
}

fn valid_schema_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
}

fn validate_tag_path(tag: &str, separator: char) -> Result<(), &'static str> {
    if tag
        .split(separator)
        .any(|segment| segment.trim().is_empty())
    {
        Err("hierarchical tags must contain a non-empty segment on both sides of every separator")
    } else {
        Ok(())
    }
}

fn validate_media_types(media_types: &[String]) -> Result<(), ImportError> {
    let mut seen = HashSet::with_capacity(media_types.len());
    for media_type in media_types {
        if media_type.trim().is_empty()
            || media_type.chars().any(char::is_whitespace)
            || !media_type.contains('/')
        {
            return Err(invalid_descriptor(format!(
                "invalid media type {media_type:?}"
            )));
        }
        if !seen.insert(media_type) {
            return Err(invalid_descriptor(format!(
                "duplicate media type {media_type:?}"
            )));
        }
    }
    Ok(())
}

fn validate_field_value(field: &DiscoveryField, value: &serde_json::Value) -> Result<(), String> {
    let valid = match field.field_type {
        DiscoveryFieldType::Text => value.is_string(),
        DiscoveryFieldType::Keyword | DiscoveryFieldType::Date | DiscoveryFieldType::Url => {
            value.as_str().is_some_and(|value| !value.trim().is_empty())
        }
        DiscoveryFieldType::KeywordList => value.as_array().is_some_and(|items| {
            let mut seen = HashSet::with_capacity(items.len());
            items.iter().all(|item| {
                item.as_str()
                    .filter(|value| !value.trim().is_empty())
                    .is_some_and(|value| seen.insert(value))
            })
        }),
        DiscoveryFieldType::Number => value.is_number(),
        DiscoveryFieldType::Boolean => value.is_boolean(),
    };
    if valid {
        Ok(())
    } else {
        let expectation = match field.field_type {
            DiscoveryFieldType::Keyword
            | DiscoveryFieldType::KeywordList
            | DiscoveryFieldType::Date
            | DiscoveryFieldType::Url => match field.field_type {
                DiscoveryFieldType::KeywordList => {
                    "expected KeywordList with non-empty unique values".into()
                }
                _ => format!("expected {:?} with a non-empty value", field.field_type),
            },
            _ => format!("expected {:?}", field.field_type),
        };
        Err(expectation)
    }
}

fn json_value_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 0,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(number) => number.to_string().len(),
        serde_json::Value::String(string) => string.len(),
        serde_json::Value::Array(values) => values.iter().map(json_value_bytes).sum(),
        serde_json::Value::Object(values) => values
            .iter()
            .map(|(key, value)| key.len() + json_value_bytes(value))
            .sum(),
    }
}

fn invalid_descriptor(message: String) -> ImportError {
    ImportError::InvalidDescriptor { message }
}


/// The result of a single load pass.
#[derive(Debug)]
pub struct LoadResult {
    /// The populated graph (nodes + resolved edges).
    pub graph: VaultGraph,
    /// Typed, bounded discovery projection. There must be exactly one document
    /// per graph node, and every field must be declared by the importer schema.
    pub search_documents: Vec<SearchDocument>,
    /// References that could not be resolved to any known node.
    /// For Obsidian: wikilinks with no matching note.
    /// For tvix: always empty (generated graphs are self-consistent).
    pub unresolved: Vec<String>,
}

/// The outcome of one [`Importer::import`] pass.
///
/// Poll-driven hosts rebuild only on [`ImportOutcome::Loaded`]; a
/// [`ImportOutcome::Unchanged`] response is proof that the source is
/// byte-for-byte what it was on this importer's previous successful import,
/// so the host keeps its current snapshot without emitting progress events
/// or rebuilding derived state.
#[derive(Debug)]
pub enum ImportOutcome {
    /// Fresh graph; hosts rebuild and swap the snapshot.
    Loaded(LoadResult),
    /// Source provably unmodified since the last import; hosts keep the
    /// current snapshot and emit nothing.
    Unchanged,
}

/// A data source that can produce a [`VaultGraph`].
///
/// Implementations are stateless request processors: each call to [`load`]
/// produces a fresh graph from the source. The caller (graph-api) owns the
/// lifecycle — caching, metrics, binary buffers, watcher reloads.
///
/// # Watching for changes
///
/// Loaders that back a live filesystem (Obsidian vault) can optionally expose
/// their root path. Loaders for static / generated data (tvix, CSV) return
/// `None`.
pub trait Loader: Send + Sync {
    /// Human-readable name for progress / UI (e.g. "obsidian", "tvix").
    fn name(&self) -> &str;

    /// Mandatory output/discovery contract for this loader.
    fn schema(&self) -> ImporterSchema;

    /// Produce a fresh graph from the source.
    fn load(&self) -> LoadResult;

    /// Produce a fresh graph through the mandatory importer boundary.
    ///
    /// Compatibility loaders default to their infallible [`Loader::load`]
    /// implementation. Loaders whose source can fail must override this method
    /// so hosts retain the previous snapshot instead of publishing a synthetic
    /// empty result. `load` may still preserve legacy diagnostic behavior for
    /// direct callers.
    fn try_load(&self) -> Result<LoadResult, ImportError> {
        Ok(self.load())
    }

    /// The root path this loader reads from, if any. Used by the watcher to
    /// know *what* to watch. Returns `None` for sources that have no
    /// filesystem root (tvix, in-memory generators).
    fn root_path(&self) -> Option<&PathBuf> {
        None
    }

    /// Additional explicit effects implemented by a compatibility loader.
    /// Read and filesystem watch effects are inferred by the blanket importer
    /// adapter; content/search/write effects must be opted into here.
    fn additional_effects(&self) -> &'static [Effect] {
        &[]
    }
}

/// Node-ID identity prefixes that are valid namespaces without a
/// CLI-constructible [`SourceKind`] variant. A package engine (tvix: Nix
/// generators as packages) emits `tvix:{source_id}:{local}` node IDs and a
/// discovery schema whose `source_kind` is that prefix even though
/// `--source=tvix` is retired; the `graph-api` self-assembly soup demo emits
/// `generate:{source_id}:{local}` nodes without any generate loader. Kept
/// separate from [`SourceKind::all`] so the CLI surface and the identity
/// allowlist stay decoupled.
pub const ENGINE_SOURCE_KINDS: &[&str] = &["tvix", "generate"];

/// Enum of known loader types. Used for CLI dispatch (`--source <name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// Walk an Obsidian vault on disk (the default).
    Obsidian,
    /// List allowlisted Kubernetes dynamic resources through kube-rs.
    Kubernetes,
    /// Import an Open Knowledge Format v0.2 bundle from the filesystem.
    Okf,
    /// Parse a bounded filesystem input with an administrator-installed,
    /// runtime-validated Pest grammar package.
    Pest,
    /// Import a vault corpus from a GitHub repository tarball (codeload,
    /// ETag-revalidated polling).
    GitHub,
    /// Read a paged JSON API through the declarative package engine
    /// (the json engine in `crates/importer`). One kind serves every JSON API: the
    /// package supplies the endpoints and mapping, and instances vary by
    /// `source_id`, exactly as Pest packages do.
    HttpJson,
    /// A versioned shared world served by the session manager
    /// (`crates/session-manager`). Not a CLI-selectable source: worlds are
    /// hosted per-world by the session-manager server.
    World,
    /// Deterministic water-sheet graph built in-process at startup by
    /// `crates/native-graph-generator` (a pool of 3-node water molecules
    /// plus one rows x cols sheet lattice). No remote endpoint, filesystem
    /// root, or package: parameters bind from `JUMP_CANNON_NATIVE_*`.
    Native,
}

impl SourceKind {
    /// Parse from a CLI string. Case-insensitive.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "obsidian" | "vault" => Some(Self::Obsidian),
            "kubernetes" | "k8s" => Some(Self::Kubernetes),
            "okf" | "open-knowledge-format" => Some(Self::Okf),
            "pest" | "grammar" => Some(Self::Pest),
            "github" => Some(Self::GitHub),
            "httpjson" | "http-json" => Some(Self::HttpJson),
            "world" => Some(Self::World),
            "native" | "water-sheet" => Some(Self::Native),
            _ => None,
        }
    }

    /// All known source kinds (for help text).
    pub fn all() -> &'static [&'static str] {
        &[
            "obsidian",
            "kubernetes",
            "okf",
            "pest",
            "github",
            "httpjson",
            "world",
            "native",
        ]
    }
}

/// Heap-allocated future used by object-safe asynchronous importer traits.
pub type ImportFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Effects an importer may request from its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Watch,
    Write,
    Search,
    ContentRead,
    ContentWrite,
}

/// Mechanism through which an importer reaches its data source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Filesystem,
    Http,
    Kubernetes,
    Grpc,
    Udp,
    InMemory,
    WasmComponent,
    Ssh,
}

/// One exact effect grant. Scope is deliberately opaque to the core: callers
/// can use paths, URLs, cluster names, namespaces, or component identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capability {
    pub effect: Effect,
    pub transport: Transport,
    pub scope: String,
}

impl Capability {
    pub fn new(effect: Effect, transport: Transport, scope: impl Into<String>) -> Self {
        Self {
            effect,
            transport,
            scope: scope.into(),
        }
    }
}

/// How the host should learn that a source may have changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchPlan {
    #[default]
    Static,
    Filesystem {
        root: PathBuf,
    },
    Poll {
        interval_ms: u64,
    },
    Push,
}

/// Stable metadata advertised by an importer implementation or manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImporterDescriptor {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub watch: WatchPlan,
    pub schema: ImporterSchema,
}

impl ImporterDescriptor {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        capabilities: Vec<Capability>,
        schema: ImporterSchema,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            capabilities,
            watch: WatchPlan::Static,
            schema,
        }
    }

    pub fn with_watch(mut self, watch: WatchPlan) -> Self {
        self.watch = watch;
        self
    }

    /// Validate identity, capabilities, and the mandatory discovery schema.
    pub fn validate(&self) -> Result<(), ImportError> {
        if self.id.trim().is_empty()
            || self.name.trim().is_empty()
            || self.version.trim().is_empty()
        {
            return Err(invalid_descriptor(
                "id, name, and version must be non-empty".into(),
            ));
        }
        if !self
            .capabilities
            .iter()
            .any(|capability| capability.effect == Effect::Read)
        {
            return Err(invalid_descriptor(
                "an importer must request at least one read capability".into(),
            ));
        }
        if self.schema.content.readable
            != self
                .capabilities
                .iter()
                .any(|capability| capability.effect == Effect::ContentRead)
        {
            return Err(invalid_descriptor(
                "content.readable must agree with ContentRead capability".into(),
            ));
        }
        if self.schema.content.writable
            != self
                .capabilities
                .iter()
                .any(|capability| capability.effect == Effect::ContentWrite)
        {
            return Err(invalid_descriptor(
                "content.writable must agree with ContentWrite capability".into(),
            ));
        }
        self.schema.validate()
    }
}

/// Progress observer an importer may report into.
///
/// The contract is deliberately minimal and object-safe so an importer can
/// take a `&dyn ImportProgress` without knowing whether the host wires it to a
/// live progress log, a metrics sink, or nothing at all. Implementations are
/// `Send + Sync` and cheap to clone through an `Arc`, so a long paged pull can
/// report from whatever task drives its I/O.
///
/// Stages are identified by an opaque `u64` handle returned from [`stage`].
/// The handle has no meaning to the importer beyond routing later
/// [`advance`], [`finish`], and [`fail`] calls back to the stage that
/// produced it.
///
/// [`stage`]: ImportProgress::stage
/// [`advance`]: ImportProgress::advance
/// [`finish`]: ImportProgress::finish
/// [`fail`]: ImportProgress::fail
pub trait ImportProgress: Send + Sync {
    /// Begin a named stage; returns a stage handle.
    fn stage(&self, label: &str) -> u64;
    /// Report progress within a stage. `fraction` is `0..=1` when a completion
    /// ratio is known, or `None` when the stage is indeterminate; `detail` is a
    /// short human line such as `"page 12, 6,000 records"`.
    fn advance(&self, stage: u64, fraction: Option<f32>, detail: &str);
    /// Mark a stage completed.
    fn finish(&self, stage: u64);
    /// Mark a stage failed with a human-readable reason.
    fn fail(&self, stage: u64, reason: &str);
    /// Emit a free-standing log line not attached to any stage.
    fn log(&self, message: &str);
}

/// [`ImportProgress`] observer that discards every event. Callers with no
/// progress feed pass `&NoProgress`.
pub struct NoProgress;

impl ImportProgress for NoProgress {
    fn stage(&self, _label: &str) -> u64 {
        0
    }
    fn advance(&self, _stage: u64, _fraction: Option<f32>, _detail: &str) {}
    fn finish(&self, _stage: u64) {}
    fn fail(&self, _stage: u64, _reason: &str) {}
    fn log(&self, _message: &str) {}
}

/// A fallible asynchronous graph importer.
///
/// The boxed-future method keeps the trait object-safe without requiring an
/// `async-trait` transformation.
pub trait Importer: Send + Sync {
    fn descriptor(&self) -> ImporterDescriptor;
    fn import<'a>(
        &'a self,
        progress: &'a dyn ImportProgress,
    ) -> ImportFuture<'a, Result<ImportOutcome, ImportError>>;

    /// Optional body reader: return the markdown body for a node whose
    /// `meta.path` is `path` (relative to the importer's own filesystem root),
    /// or `None` when this importer doesn't surface bodies. Default is `None`.
    /// Hosts that serve per-source bodies (see [`Effect::ContentRead`]) prefer
    /// this over a shared filesystem read so each importer can project its
    /// own body semantics (e.g. OKF falls back to the `description`
    /// frontmatter when the markdown body is empty). The host already holds
    /// the matching capability; importers don't re-authorize.
    fn read_body(&self, _path: &str) -> Option<String> {
        None
    }

    /// True when the last import answered from expired cached source data.
    /// The host keeps that snapshot and schedules one revalidating import.
    fn served_stale(&self) -> bool {
        false
    }
}

/// Compatibility bridge: every existing synchronous [`Loader`] is also an
/// asynchronous [`Importer`]. The synchronous work runs when the future is
/// polled; hosts should use a blocking executor for loaders that perform I/O.
impl<T> Importer for T
where
    T: Loader + ?Sized,
{
    fn descriptor(&self) -> ImporterDescriptor {
        let (transport, scope, watch) = match self.root_path() {
            Some(root) => (
                Transport::Filesystem,
                root.to_string_lossy().into_owned(),
                WatchPlan::Filesystem { root: root.clone() },
            ),
            None => (
                Transport::InMemory,
                self.name().to_string(),
                WatchPlan::Static,
            ),
        };
        let mut capabilities = vec![Capability::new(Effect::Read, transport, scope.clone())];
        if !matches!(watch, WatchPlan::Static) {
            capabilities.push(Capability::new(Effect::Watch, transport, scope.clone()));
        }
        capabilities.extend(
            self.additional_effects()
                .iter()
                .copied()
                .map(|effect| Capability::new(effect, transport, scope.clone())),
        );
        ImporterDescriptor::new(
            self.name(),
            self.name(),
            env!("CARGO_PKG_VERSION"),
            capabilities,
            self.schema(),
        )
        .with_watch(watch)
    }

    fn import<'a>(
        &'a self,
        _progress: &'a dyn ImportProgress,
    ) -> ImportFuture<'a, Result<ImportOutcome, ImportError>> {
        Box::pin(async move { Ok(ImportOutcome::Loaded(self.try_load()?)) })
    }
}

/// An importer paired with authority selected by its host.
///
/// Importer descriptors only request capabilities. They never grant their own
/// effects. The host constructs this wrapper from independently selected exact
/// grants; every import preflights all requested read effects before importer
/// code can touch its source.
pub struct HostedImporter {
    importer: Box<dyn Importer>,
    grants: HashSet<Capability>,
}

impl HostedImporter {
    pub fn new(
        importer: Box<dyn Importer>,
        grants: impl IntoIterator<Item = Capability>,
    ) -> Result<Self, ImportError> {
        let descriptor = importer.descriptor();
        descriptor.validate()?;

        let mut exact_grants = HashSet::new();
        for grant in grants {
            if !descriptor.capabilities.contains(&grant) {
                return Err(ImportError::CapabilityDenied { capability: grant });
            }
            exact_grants.insert(grant);
        }

        Ok(Self {
            importer,
            grants: exact_grants,
        })
    }

    pub fn descriptor(&self) -> ImporterDescriptor {
        self.importer.descriptor()
    }

    /// Return whether the host granted this exact declared capability.
    pub fn is_authorized(&self, capability: &Capability) -> bool {
        self.importer.descriptor().capabilities.contains(capability)
            && self.grants.contains(capability)
    }

    pub fn authorize(&self, capability: &Capability) -> Result<(), ImportError> {
        if self.is_authorized(capability) {
            Ok(())
        } else {
            Err(ImportError::CapabilityDenied {
                capability: capability.clone(),
            })
        }
    }
}

impl Importer for HostedImporter {
    fn descriptor(&self) -> ImporterDescriptor {
        self.importer.descriptor()
    }

    fn read_body(&self, path: &str) -> Option<String> {
        self.importer.read_body(path)
    }

    fn served_stale(&self) -> bool {
        self.importer.served_stale()
    }

    fn import<'a>(
        &'a self,
        progress: &'a dyn ImportProgress,
    ) -> ImportFuture<'a, Result<ImportOutcome, ImportError>> {
        Box::pin(async move {
            let descriptor = self.importer.descriptor();
            descriptor.validate()?;
            for capability in descriptor
                .capabilities
                .iter()
                .filter(|capability| capability.effect == Effect::Read)
            {
                self.authorize(capability)?;
            }
            match self.importer.import(progress).await? {
                ImportOutcome::Loaded(result) => {
                    descriptor.schema.validate_result(&result)?;
                    Ok(ImportOutcome::Loaded(result))
                }
                // The schema validates a LoadResult; an unchanged response
                // carries no graph and passes through untouched.
                outcome @ ImportOutcome::Unchanged => Ok(outcome),
            }
        })
    }
}

/// Raw payload acquired from one source object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub origin: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Source payload after a pure decoder has interpreted its wire format.
///
/// The connector's acquisition [`metadata`](Self::metadata) rides through
/// decoding unchanged: a decoder interprets bytes, it does not get to decide
/// which query produced them. Multi-endpoint connectors depend on this to tell
/// a mapper which collection a document came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecodedRecord {
    pub origin: String,
    pub value: serde_json::Value,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// A write requested against a source connector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteRequest {
    pub origin: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Connector acknowledgement for a completed write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteReceipt {
    pub origin: String,
    pub bytes_written: u64,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Errors crossing the importer boundary. Variants retain the stage and origin
/// so callers can report failures without parsing display strings.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImportError {
    #[error("invalid importer descriptor: {message}")]
    InvalidDescriptor { message: String },
    #[error("capability denied: {capability:?}")]
    CapabilityDenied { capability: Capability },
    #[error("source read failed at {origin}: {message}")]
    SourceRead { origin: String, message: String },
    #[error("source write failed at {origin}: {message}")]
    SourceWrite { origin: String, message: String },
    #[error("decode failed at {origin}: {message}")]
    Decode { origin: String, message: String },
    #[error(
        "unsupported input media type {content_type:?} at {origin}; importer accepts {accepted:?}"
    )]
    UnsupportedMediaType {
        origin: String,
        content_type: String,
        accepted: Vec<String>,
    },
    #[error("graph mapping failed: {message}")]
    Map { message: String },
    #[error("effect {effect:?} is unsupported")]
    UnsupportedEffect { effect: Effect },
}

/// Effectful source boundary. Implementations may read from files, remote APIs,
/// streams, or component hosts; parsing is intentionally delegated to
/// [`Decoder`].
pub trait SourceConnector: Send + Sync {
    /// Exact capabilities required for `effect` on this configured connector.
    /// Connectors that aggregate multiple independently scoped queries return
    /// one entry per query.
    fn capabilities(&self, effect: Effect) -> Vec<Capability>;

    fn read<'a>(
        &'a self,
        progress: &'a dyn ImportProgress,
    ) -> ImportFuture<'a, Result<Vec<SourceRecord>, ImportError>>;

    /// True when the last [`SourceConnector::read`] used expired cached
    /// bodies instead of the live source.
    fn served_stale(&self) -> bool {
        false
    }

    fn write<'a>(
        &'a self,
        _request: WriteRequest,
    ) -> ImportFuture<'a, Result<WriteReceipt, ImportError>> {
        Box::pin(async move {
            Err(ImportError::UnsupportedEffect {
                effect: Effect::Write,
            })
        })
    }
}

/// Pure wire-format decoder. It has no authority to perform I/O.
pub trait Decoder: Send + Sync {
    fn decode(&self, record: SourceRecord) -> Result<DecodedRecord, ImportError>;
}

/// Pure mapping from decoded source records into the application's graph IR.
pub trait GraphMapper: Send + Sync {
    fn map(&self, records: Vec<DecodedRecord>) -> Result<LoadResult, ImportError>;
}

/// Composes acquisition, decoding, and graph mapping while verifying that all
/// connector requirements are declared. [`HostedImporter`] independently owns
/// and enforces the exact grant set before this pipeline runs.
pub struct ImportPipeline {
    descriptor: ImporterDescriptor,
    connector: Box<dyn SourceConnector>,
    decoder: Box<dyn Decoder>,
    mapper: Box<dyn GraphMapper>,
    /// Content hash of the connector output behind this pipeline's last
    /// successful import. A repeat [`Importer::import`] over identical
    /// records short-circuits to [`ImportOutcome::Unchanged`] before any
    /// decode or mapping work, so a polling host's idle tick costs one
    /// connector read and nothing else.
    last_hash: Mutex<Option<u64>>,
}

impl ImportPipeline {
    pub fn new(
        descriptor: ImporterDescriptor,
        connector: Box<dyn SourceConnector>,
        decoder: Box<dyn Decoder>,
        mapper: Box<dyn GraphMapper>,
    ) -> Result<Self, ImportError> {
        descriptor.validate()?;
        if descriptor.schema.input_media_types.is_empty() {
            return Err(ImportError::InvalidDescriptor {
                message: "connector-backed importer must declare at least one input media type"
                    .into(),
            });
        }

        let reads = connector.capabilities(Effect::Read);
        if reads.is_empty() {
            return Err(ImportError::InvalidDescriptor {
                message: "connector must require at least one read capability".into(),
            });
        }
        for read in &reads {
            if !descriptor.capabilities.contains(read) {
                return Err(ImportError::InvalidDescriptor {
                    message: format!("connector read capability is not declared: {read:?}"),
                });
            }
        }

        if !matches!(descriptor.watch, WatchPlan::Static) {
            let watches = connector.capabilities(Effect::Watch);
            if watches.is_empty() {
                return Err(ImportError::InvalidDescriptor {
                    message: "watch plan must require at least one watch capability".into(),
                });
            }
            for watch in &watches {
                if !descriptor.capabilities.contains(watch) {
                    return Err(ImportError::InvalidDescriptor {
                        message: format!("watch plan lacks its exact capability: {watch:?}"),
                    });
                }
            }
        }

        Ok(Self {
            descriptor,
            connector,
            decoder,
            mapper,
            last_hash: Mutex::new(None),
        })
    }

    /// Lock the unchanged gate.
    fn gate(&self) -> parking_lot::MutexGuard<'_, Option<u64>> {
        self.last_hash.lock()
    }

    pub fn descriptor(&self) -> &ImporterDescriptor {
        &self.descriptor
    }

    pub fn watch_plan(&self) -> &WatchPlan {
        &self.descriptor.watch
    }

    /// Execute connector -> decoder -> mapper in that order, reporting the
    /// decode and map phases as their own stages so a long import stays
    /// visible after acquisition finishes.
    ///
    /// Unlike [`Importer::import`], `run` ignores the unchanged gate: it
    /// always decodes and maps, which makes it the force-refresh escape
    /// hatch for hosts that know the source changed.
    pub async fn run(&self, progress: &dyn ImportProgress) -> Result<LoadResult, ImportError> {
        let source_records = self.connector.read(progress).await?;
        self.decode_and_map(source_records, progress)
    }

    /// Media-type check -> decode -> map -> output validation over records
    /// one connector read already produced, reporting the decode and map
    /// phases through `progress`.
    fn decode_and_map(
        &self,
        source_records: Vec<SourceRecord>,
        progress: &dyn ImportProgress,
    ) -> Result<LoadResult, ImportError> {
        for record in &source_records {
            let actual_media_type = record
                .content_type
                .split_once(';')
                .map_or(record.content_type.as_str(), |(media_type, _)| media_type)
                .trim();
            if !self
                .descriptor
                .schema
                .input_media_types
                .iter()
                .any(|accepted| accepted.eq_ignore_ascii_case(actual_media_type))
            {
                return Err(ImportError::UnsupportedMediaType {
                    origin: record.origin.clone(),
                    content_type: record.content_type.clone(),
                    accepted: self.descriptor.schema.input_media_types.clone(),
                });
            }
        }
        let decode_stage = progress.stage(&format!("Decoding {} records", source_records.len()));
        let decoded = match source_records
            .into_iter()
            .map(|record| self.decoder.decode(record))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(decoded) => decoded,
            Err(error) => {
                progress.fail(decode_stage, &error.to_string());
                return Err(error);
            }
        };
        progress.finish(decode_stage);
        let map_stage = progress.stage("Projecting graph");
        let result = match self.mapper.map(decoded) {
            Ok(result) => result,
            Err(error) => {
                progress.fail(map_stage, &error.to_string());
                return Err(error);
            }
        };
        progress.finish(map_stage);
        self.descriptor.schema.validate_result(&result)?;
        Ok(result)
    }
}

impl Importer for ImportPipeline {
    fn descriptor(&self) -> ImporterDescriptor {
        self.descriptor.clone()
    }

    fn served_stale(&self) -> bool {
        self.connector.served_stale()
    }

    /// Import with the unchanged gate: records whose content hash matches
    /// the last successful import return [`ImportOutcome::Unchanged`]
    /// without any decode or mapping work — and without any user-visible
    /// progress. The connector read reports through a buffer that is
    /// replayed into `progress` only when the gate lets the import proceed
    /// (or the read fails), so a polling host's idle tick stays silent
    /// instead of flashing fetch stages that lead nowhere. The hash is
    /// stored only after a fully validated load, so a failing pipeline
    /// keeps retrying (and reporting) its error on every tick. When the
    /// gate lets the import proceed, the decode and map phases report
    /// through `progress` directly.
    fn import<'a>(
        &'a self,
        progress: &'a dyn ImportProgress,
    ) -> ImportFuture<'a, Result<ImportOutcome, ImportError>> {
        Box::pin(async move {
            let buffered = BufferingProgress::default();
            let source_records = match self.connector.read(&buffered).await {
                Ok(records) => records,
                Err(error) => {
                    // A failing read is real work with a real story: the
                    // fetch stages up to the failure stay visible.
                    buffered.replay_into(progress);
                    return Err(error);
                }
            };
            let hash = content_hash(&source_records);
            if self.gate().is_some_and(|last| last == hash) {
                return Ok(ImportOutcome::Unchanged);
            }
            buffered.replay_into(progress);
            let result = self.decode_and_map(source_records, progress)?;
            *self.gate() = Some(hash);
            Ok(ImportOutcome::Loaded(result))
        })
    }
}

/// One recorded [`ImportProgress`] call, in emission order.
#[derive(Debug, Clone, PartialEq)]
enum ProgressEvent {
    Stage { id: u64, label: String },
    Advance { stage: u64, fraction: Option<f32>, detail: String },
    Finish { stage: u64 },
    Fail { stage: u64, reason: String },
    Log { message: String },
}

/// [`ImportProgress`] sink that records events instead of forwarding them,
/// so the unchanged gate can decide after the read whether the fetch story
/// is worth telling. Stage ids are buffer-local; replay remaps them onto
/// the real sink's ids in emission order.
#[derive(Default)]
struct BufferingProgress {
    events: Mutex<Vec<ProgressEvent>>,
    next_stage: Mutex<u64>,
}

impl BufferingProgress {
    /// Forward every recorded event into `sink`, in order, allocating fresh
    /// stage ids and translating the buffered references.
    fn replay_into(&self, sink: &dyn ImportProgress) {
        let events = self.events.lock();
        let mut ids = std::collections::HashMap::new();
        for event in events.iter() {
            match event {
                ProgressEvent::Stage { id, label } => {
                    let real = sink.stage(label);
                    ids.insert(*id, real);
                }
                ProgressEvent::Advance { stage, fraction, detail } => {
                    if let Some(real) = ids.get(stage) {
                        sink.advance(*real, *fraction, detail);
                    }
                }
                ProgressEvent::Finish { stage } => {
                    if let Some(real) = ids.get(stage) {
                        sink.finish(*real);
                    }
                }
                ProgressEvent::Fail { stage, reason } => {
                    if let Some(real) = ids.get(stage) {
                        sink.fail(*real, reason);
                    }
                }
                ProgressEvent::Log { message } => sink.log(message),
            }
        }
    }
}

impl ImportProgress for BufferingProgress {
    fn stage(&self, label: &str) -> u64 {
        let mut next = self.next_stage.lock();
        let id = *next;
        *next += 1;
        self.events.lock().push(ProgressEvent::Stage {
            id,
            label: label.to_owned(),
        });
        id
    }

    fn advance(&self, stage: u64, fraction: Option<f32>, detail: &str) {
        self.events.lock().push(ProgressEvent::Advance {
            stage,
            fraction,
            detail: detail.to_owned(),
        });
    }

    fn finish(&self, stage: u64) {
        self.events.lock().push(ProgressEvent::Finish { stage });
    }

    fn fail(&self, stage: u64, reason: &str) {
        self.events.lock().push(ProgressEvent::Fail {
            stage,
            reason: reason.to_owned(),
        });
    }

    fn log(&self, message: &str) {
        self.events.lock().push(ProgressEvent::Log {
            message: message.to_owned(),
        });
    }
}

/// Deterministic digest over one connector read, folded in collection order:
/// record count, then each record's origin, content type, byte length,
/// bytes, and metadata all participate, so any observable source change —
/// including reordering — forces a reload.
fn content_hash(records: &[SourceRecord]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    records.len().hash(&mut hasher);
    for record in records {
        record.origin.hash(&mut hasher);
        record.content_type.hash(&mut hasher);
        record.bytes.len().hash(&mut hasher);
        record.bytes.hash(&mut hasher);
        record.metadata.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod importer_tests {
    use std::sync::Arc;

    use parking_lot::Mutex;
    use serde_json::json;
    use vault_data::VaultNode;

    use super::*;

    type Trace = Arc<Mutex<Vec<String>>>;

    fn capability(effect: Effect, scope: &str) -> Capability {
        Capability::new(effect, Transport::InMemory, scope)
    }

    fn test_schema() -> ImporterSchema {
        ImporterSchema::new(
            "generate",
            vec![
                DiscoveryField::new("id", DiscoveryFieldType::Keyword, true).searchable(2),
                DiscoveryField::new("title", DiscoveryFieldType::Text, true)
                    .searchable(3)
                    .snippet(),
                DiscoveryField::new("tags", DiscoveryFieldType::KeywordList, true)
                    .searchable(2)
                    .facetable(),
            ],
            vec![EdgeTypeSchema::directed(
                "relationship",
                "Test relationship",
            )],
            TagHierarchySchema::slash(),
        )
        .with_input_media_types(["text/plain"])
    }

    fn descriptor(capabilities: Vec<Capability>) -> ImporterDescriptor {
        ImporterDescriptor::new("fake", "Fake", "1", capabilities, test_schema())
    }

    /// Namespaced test node ID: `{source_kind}:{source_id}:{local}` for the
    /// `generate`/`fixture` test namespace.
    const N1: &str = "generate:fixture:n1";

    fn one_node_result(document: SearchDocument) -> LoadResult {
        let mut graph = VaultGraph::new();
        graph.add_node(VaultNode {
            id: N1.into(),
            meta: vault_data::NodeMeta {
                source_id: "fixture".into(),
                title: "Node one".into(),
                tags: vec!["fixture".into()],
                ..Default::default()
            },
            ..Default::default()
        });
        LoadResult {
            graph,
            search_documents: vec![document],
            unresolved: Vec::new(),
        }
    }

    fn valid_document() -> SearchDocument {
        SearchDocument::new(N1)
            .with("id", N1)
            .with("title", "Node one")
            .with("tags", json!(["fixture"]))
    }

    #[test]
    fn discovery_schema_rejects_missing_and_duplicate_core_fields() {
        for missing in ["id", "title", "tags"] {
            let mut schema = test_schema();
            schema.fields.retain(|field| field.key != missing);
            let error = schema.validate().unwrap_err().to_string();
            assert!(
                error.contains(&format!("required field \"{missing}\"")),
                "{missing}: {error}"
            );
        }

        let mut schema = test_schema();
        schema.fields.push(schema.fields[0].clone());
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("duplicate discovery field key \"id\""),
            "{error}"
        );

        let mut schema = test_schema();
        schema.fields.push(DiscoveryField::new(
            "invalid key",
            DiscoveryFieldType::Keyword,
            false,
        ));
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("invalid discovery field key \"invalid key\""),
            "{error}"
        );

        let mut schema = test_schema();
        schema.fields.push(DiscoveryField::new(
            "invalid-key",
            DiscoveryFieldType::Keyword,
            false,
        ));
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("invalid discovery field key \"invalid-key\""),
            "{error}"
        );
    }

    #[test]
    fn discovery_schema_rejects_invalid_core_field_contracts() {
        let mut schema = test_schema();
        schema.field_mut("title").field_type = DiscoveryFieldType::Keyword;
        schema.field_mut("title").snippet = false;
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("field \"title\" must be required, searchable"),
            "{error}"
        );

        let mut schema = test_schema();
        schema.field_mut("tags").searchable = false;
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("field \"tags\" must be required, searchable, facetable"),
            "{error}"
        );

        let mut schema = test_schema();
        schema.field_mut("tags").facetable = false;
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("field \"tags\" must be required, searchable, facetable"),
            "{error}"
        );

        let mut schema = test_schema();
        schema.field_mut("id").default_value = Some(json!("default-id"));
        let error = schema.validate().unwrap_err().to_string();
        assert!(error.contains("and have no default"), "{error}");
    }

    #[test]
    fn discovery_schema_requires_the_application_tag_hierarchy() {
        test_schema().validate().unwrap();

        let mut invalid_separator = test_schema();
        invalid_separator.tag_hierarchy.separator = ':';
        let error = invalid_separator.validate().unwrap_err().to_string();
        assert!(error.contains("application-wide '/' delimiter"), "{error}");

        let mut serialized = serde_json::to_value(test_schema()).unwrap();
        serialized.as_object_mut().unwrap().remove("tag_hierarchy");
        let error = serde_json::from_value::<ImporterSchema>(serialized).unwrap_err();
        assert!(error.to_string().contains("missing field `tag_hierarchy`"));
    }

    #[test]
    fn discovery_documents_reject_missing_undeclared_and_wrong_typed_fields() {
        let schema = test_schema();

        let missing = SearchDocument::new(N1)
            .with("id", N1)
            .with("tags", json!([]));
        let error = schema
            .validate_result(&one_node_result(missing))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("missing required field \"title\""),
            "{error}"
        );

        let undeclared = valid_document().with("secret", "must not be indexed");
        let error = schema
            .validate_result(&one_node_result(undeclared))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("emitted undeclared field \"secret\""),
            "{error}"
        );

        let wrong_type = SearchDocument::new(N1)
            .with("id", N1)
            .with("title", "Node one")
            .with("tags", "fixture");
        let error = schema
            .validate_result(&one_node_result(wrong_type))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("invalid field \"tags\": expected KeywordList"),
            "{error}"
        );

        let mut schema = test_schema();
        let mut sensitive = DiscoveryField::new("secret", DiscoveryFieldType::Keyword, false);
        sensitive.sensitive = true;
        schema.fields.push(sensitive);
        let error = schema
            .validate_result(&one_node_result(
                valid_document().with("secret", "must not enter discovery"),
            ))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("emitted sensitive field \"secret\""),
            "{error}"
        );
    }

    #[test]
    fn discovery_documents_must_be_one_to_one_with_graph_nodes() {
        let schema = test_schema();
        let mut result = one_node_result(valid_document());
        result.search_documents.push(valid_document());
        let error = schema.validate_result(&result).unwrap_err().to_string();
        assert!(
            error.contains("2 search documents for 1 graph nodes"),
            "{error}"
        );

        let unknown = SearchDocument::new("unknown")
            .with("id", "unknown")
            .with("title", "Unknown")
            .with("tags", json!([]));
        let error = schema
            .validate_result(&one_node_result(unknown))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("references unknown node \"unknown\""),
            "{error}"
        );
    }

    #[test]
    fn discovery_documents_match_canonical_identity_title_and_tags() {
        let schema = test_schema();

        let mismatched_id = SearchDocument::new(N1)
            .with("id", "another-id")
            .with("title", "Node one")
            .with("tags", json!(["fixture"]));
        let error = schema
            .validate_result(&one_node_result(mismatched_id))
            .unwrap_err()
            .to_string();
        assert!(error.contains("indexes mismatched id"), "{error}");

        let mismatched_title = SearchDocument::new(N1)
            .with("id", N1)
            .with("title", "Different title")
            .with("tags", json!(["fixture"]));
        let error = schema
            .validate_result(&one_node_result(mismatched_title))
            .unwrap_err()
            .to_string();
        assert!(error.contains("canonical non-empty title"), "{error}");

        let mismatched_tags = SearchDocument::new(N1)
            .with("id", N1)
            .with("title", "Node one")
            .with("tags", json!(["different"]));
        let error = schema
            .validate_result(&one_node_result(mismatched_tags))
            .unwrap_err()
            .to_string();
        assert!(error.contains("canonical tags"), "{error}");

        let mut malformed_result = one_node_result(
            SearchDocument::new(N1)
                .with("id", N1)
                .with("title", "Node one")
                .with("tags", json!(["foo//bar"])),
        );
        malformed_result
            .graph
            .nodes
            .get_mut(N1)
            .unwrap()
            .meta
            .tags = vec!["foo//bar".into()];
        let error = schema
            .validate_result(&malformed_result)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid tag \"foo//bar\""), "{error}");
    }

    trait FieldMut {
        fn field_mut(&mut self, key: &str) -> &mut DiscoveryField;
    }

    impl FieldMut for ImporterSchema {
        fn field_mut(&mut self, key: &str) -> &mut DiscoveryField {
            self.fields
                .iter_mut()
                .find(|field| field.key == key)
                .expect("test field")
        }
    }

    #[test]
    fn source_kind_accepts_okf_names() {
        assert_eq!(SourceKind::parse("okf"), Some(SourceKind::Okf));
        assert_eq!(
            SourceKind::parse("OPEN-KNOWLEDGE-FORMAT"),
            Some(SourceKind::Okf)
        );
        assert!(SourceKind::all().contains(&"okf"));
    }

    #[test]
    fn source_kind_accepts_native_names() {
        assert_eq!(SourceKind::parse("native"), Some(SourceKind::Native));
        assert_eq!(SourceKind::parse("WATER-SHEET"), Some(SourceKind::Native));
        assert!(SourceKind::all().contains(&"native"));
        // The generated source is a real SourceKind, not a package-engine
        // prefix: schemas may declare source_kind "native".
        assert!(!ENGINE_SOURCE_KINDS.contains(&"native"));
    }

    struct FakeConnector {
        trace: Trace,
        scope: String,
        records: Arc<Mutex<Vec<SourceRecord>>>,
        error: Option<ImportError>,
    }

    impl SourceConnector for FakeConnector {
        fn capabilities(&self, effect: Effect) -> Vec<Capability> {
            vec![capability(effect, &self.scope)]
        }

        fn read<'a>(
            &'a self,
            _progress: &'a dyn ImportProgress,
        ) -> ImportFuture<'a, Result<Vec<SourceRecord>, ImportError>> {
            Box::pin(async move {
                self.trace.lock().push("read".into());
                if let Some(error) = &self.error {
                    return Err(error.clone());
                }
                Ok(self.records.lock().clone())
            })
        }

        fn write<'a>(
            &'a self,
            request: WriteRequest,
        ) -> ImportFuture<'a, Result<WriteReceipt, ImportError>> {
            Box::pin(async move {
                self.trace.lock().push("write".into());
                Ok(WriteReceipt {
                    origin: request.origin,
                    bytes_written: request.bytes.len() as u64,
                    metadata: BTreeMap::new(),
                })
            })
        }
    }

    struct FakeDecoder {
        trace: Trace,
        fail_at: Option<String>,
    }

    impl Decoder for FakeDecoder {
        fn decode(&self, record: SourceRecord) -> Result<DecodedRecord, ImportError> {
            self.trace
                .lock()
                .push(format!("decode:{}", record.origin));
            if self.fail_at.as_deref() == Some(&record.origin) {
                return Err(ImportError::Decode {
                    origin: record.origin,
                    message: "bad record".into(),
                });
            }
            let text = String::from_utf8(record.bytes).map_err(|error| ImportError::Decode {
                origin: record.origin.clone(),
                message: error.to_string(),
            })?;
            Ok(DecodedRecord {
                origin: record.origin,
                value: json!({ "text": text }),
                metadata: record.metadata,
            })
        }
    }

    struct FakeMapper {
        trace: Trace,
    }

    impl GraphMapper for FakeMapper {
        fn map(&self, records: Vec<DecodedRecord>) -> Result<LoadResult, ImportError> {
            self.trace.lock().push("map".into());
            let mut graph = VaultGraph::new();
            let mut search_documents = Vec::new();
            for record in records {
                let id = format!("generate:fake:{}", record.origin);
                graph.add_node(VaultNode {
                    id: id.clone(),
                    meta: vault_data::NodeMeta {
                        source_id: "fake".into(),
                        title: id.clone(),
                        tags: Vec::new(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
                search_documents.push(
                    SearchDocument::new(&id)
                        .with("id", id.clone())
                        .with("title", id)
                        .with("tags", serde_json::json!([])),
                );
            }
            Ok(LoadResult {
                graph,
                search_documents,
                unresolved: Vec::new(),
            })
        }
    }

    fn record(origin: &str, body: &str) -> SourceRecord {
        SourceRecord {
            origin: origin.into(),
            content_type: "text/plain".into(),
            bytes: body.as_bytes().to_vec(),
            metadata: BTreeMap::new(),
        }
    }

    fn pipeline(
        trace: &Trace,
        records: Vec<SourceRecord>,
        fail_at: Option<&str>,
    ) -> Result<ImportPipeline, ImportError> {
        let read = capability(Effect::Read, "fixture");
        ImportPipeline::new(
            descriptor(vec![read]),
            Box::new(FakeConnector {
                trace: trace.clone(),
                scope: "fixture".into(),
                records: Arc::new(Mutex::new(records)),
                error: None,
            }),
            Box::new(FakeDecoder {
                trace: trace.clone(),
                fail_at: fail_at.map(str::to_string),
            }),
            Box::new(FakeMapper {
                trace: trace.clone(),
            }),
        )
    }

    #[tokio::test]
    async fn pipeline_runs_connector_then_decoder_then_mapper() {
        let trace = Trace::default();
        let read = capability(Effect::Read, "fixture");
        let pipeline =
            pipeline(&trace, vec![record("a", "one"), record("b", "two")], None).unwrap();
        let importer: Box<dyn Importer> =
            Box::new(HostedImporter::new(Box::new(pipeline), [read]).unwrap());

        assert_eq!(importer.descriptor().id, "fake");
        let ImportOutcome::Loaded(loaded) = importer.import(&NoProgress).await.unwrap() else {
            panic!("first import must load a fresh graph");
        };

        assert_eq!(loaded.graph.node_count(), 2);
        assert_eq!(
            *trace.lock(),
            ["read", "decode:a", "decode:b", "map"]
        );
    }

    #[tokio::test]
    async fn identical_records_report_unchanged_without_decode_or_map() {
        let trace = Trace::default();
        let read = capability(Effect::Read, "fixture");
        let pipeline =
            pipeline(&trace, vec![record("a", "one"), record("b", "two")], None).unwrap();
        let importer = HostedImporter::new(Box::new(pipeline), [read]).unwrap();

        let ImportOutcome::Loaded(first) = importer.import(&NoProgress).await.unwrap() else {
            panic!("first import must load a fresh graph");
        };
        assert_eq!(first.graph.node_count(), 2);

        // The idle poll re-reads the source — the conditional fetch is how
        // change is detected — but must not decode or map again.
        assert!(matches!(
            importer.import(&NoProgress).await.unwrap(),
            ImportOutcome::Unchanged
        ));
        assert_eq!(
            *trace.lock(),
            ["read", "decode:a", "decode:b", "map", "read"]
        );
    }

    #[tokio::test]
    async fn changed_records_reload_after_an_unchanged_tick() {
        let trace = Trace::default();
        let records = Arc::new(Mutex::new(vec![record("a", "one")]));
        let read = capability(Effect::Read, "fixture");
        let pipeline = ImportPipeline::new(
            descriptor(vec![read.clone()]),
            Box::new(FakeConnector {
                trace: trace.clone(),
                scope: "fixture".into(),
                records: records.clone(),
                error: None,
            }),
            Box::new(FakeDecoder {
                trace: trace.clone(),
                fail_at: None,
            }),
            Box::new(FakeMapper {
                trace: trace.clone(),
            }),
        )
        .unwrap();
        let importer = HostedImporter::new(Box::new(pipeline), [read]).unwrap();

        let ImportOutcome::Loaded(_) = importer.import(&NoProgress).await.unwrap() else {
            panic!("first import must load a fresh graph");
        };
        assert!(matches!(
            importer.import(&NoProgress).await.unwrap(),
            ImportOutcome::Unchanged
        ));

        records.lock()[0] = record("a", "mutated");
        let ImportOutcome::Loaded(third) = importer.import(&NoProgress).await.unwrap() else {
            panic!("changed records must reload");
        };
        assert_eq!(third.graph.node_count(), 1);
        assert_eq!(
            *trace.lock(),
            [
                "read",
                "decode:a",
                "map",
                "read",
                "read",
                "decode:a",
                "map"
            ]
        );
    }

    /// A connector that reports a fetch stage during `read`, the way the
    /// httpjson engine reports one stage per collection.
    struct StagingConnector {
        records: Arc<Mutex<Vec<SourceRecord>>>,
        fail: bool,
    }

    impl SourceConnector for StagingConnector {
        fn capabilities(&self, effect: Effect) -> Vec<Capability> {
            vec![capability(effect, "fixture")]
        }

        fn read<'a>(
            &'a self,
            progress: &'a dyn ImportProgress,
        ) -> ImportFuture<'a, Result<Vec<SourceRecord>, ImportError>> {
            Box::pin(async move {
                let stage = progress.stage("Fetching records from fixture");
                progress.advance(stage, None, "1 page");
                if self.fail {
                    progress.fail(stage, "boom");
                    return Err(ImportError::SourceRead {
                        origin: "fixture".into(),
                        message: "boom".into(),
                    });
                }
                progress.finish(stage);
                Ok(self.records.lock().clone())
            })
        }

        fn write<'a>(
            &'a self,
            _request: WriteRequest,
        ) -> ImportFuture<'a, Result<WriteReceipt, ImportError>> {
            Box::pin(async move {
                Err(ImportError::UnsupportedEffect {
                    effect: Effect::Write,
                })
            })
        }
    }

    /// An [`ImportProgress`] sink recording each call as a compact string.
    #[derive(Default)]
    struct RecordingProgress {
        events: Mutex<Vec<String>>,
        next_stage: Mutex<u64>,
    }

    impl RecordingProgress {
        fn events(&self) -> Vec<String> {
            self.events.lock().clone()
        }
    }

    impl ImportProgress for RecordingProgress {
        fn stage(&self, label: &str) -> u64 {
            let mut next = self.next_stage.lock();
            let id = *next;
            *next += 1;
            self.events.lock().push(format!("stage:{id}:{label}"));
            id
        }

        fn advance(&self, stage: u64, _fraction: Option<f32>, detail: &str) {
            self.events.lock().push(format!("advance:{stage}:{detail}"));
        }

        fn finish(&self, stage: u64) {
            self.events.lock().push(format!("finish:{stage}"));
        }

        fn fail(&self, stage: u64, reason: &str) {
            self.events.lock().push(format!("fail:{stage}:{reason}"));
        }

        fn log(&self, message: &str) {
            self.events.lock().push(format!("log:{message}"));
        }
    }

    fn staging_pipeline(
        records: Arc<Mutex<Vec<SourceRecord>>>,
        fail: bool,
    ) -> ImportPipeline {
        let read = capability(Effect::Read, "fixture");
        let trace = Trace::default();
        ImportPipeline::new(
            descriptor(vec![read]),
            Box::new(StagingConnector { records, fail }),
            Box::new(FakeDecoder {
                trace: trace.clone(),
                fail_at: None,
            }),
            Box::new(FakeMapper { trace }),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn unchanged_tick_suppresses_fetch_progress() {
        let records = Arc::new(Mutex::new(vec![record("a", "one")]));
        let pipeline = staging_pipeline(records, false);
        let progress = RecordingProgress::default();

        let ImportOutcome::Loaded(_) = pipeline.import(&progress).await.unwrap() else {
            panic!("first import must load a fresh graph");
        };
        assert!(
            progress
                .events()
                .iter()
                .any(|event| event.starts_with("stage:") && event.contains("Fetching")),
            "the first load tells the fetch story: {:?}",
            progress.events()
        );

        let opened = progress.events().len();
        assert!(matches!(
            pipeline.import(&progress).await.unwrap(),
            ImportOutcome::Unchanged
        ));
        assert_eq!(
            progress.events().len(),
            opened,
            "an unchanged tick emits no progress at all: {:?}",
            progress.events()
        );
    }

    #[tokio::test]
    async fn changed_tick_replays_the_buffered_fetch_story() {
        let records = Arc::new(Mutex::new(vec![record("a", "one")]));
        let pipeline = staging_pipeline(records.clone(), false);
        let progress = RecordingProgress::default();

        let ImportOutcome::Loaded(_) = pipeline.import(&progress).await.unwrap() else {
            panic!("first import must load a fresh graph");
        };
        assert!(matches!(
            pipeline.import(&progress).await.unwrap(),
            ImportOutcome::Unchanged
        ));

        records.lock()[0] = record("a", "mutated");
        let before = progress.events().len();
        let ImportOutcome::Loaded(_) = pipeline.import(&progress).await.unwrap() else {
            panic!("changed records must reload");
        };
        let new_events = &progress.events()[before..];
        assert!(
            new_events
                .iter()
                .any(|event| event.starts_with("stage:") && event.contains("Fetching")),
            "a changed tick replays the buffered fetch stages: {new_events:?}"
        );
        let fetch = new_events
            .iter()
            .position(|event| event.contains("Fetching"))
            .unwrap();
        let finish = new_events
            .iter()
            .position(|event| event.starts_with("finish:"))
            .unwrap();
        assert!(fetch < finish, "stage opens before it finishes: {new_events:?}");
    }

    #[tokio::test]
    async fn failed_read_replays_the_fetch_failure() {
        let records = Arc::new(Mutex::new(vec![record("a", "one")]));
        let pipeline = staging_pipeline(records, true);
        let progress = RecordingProgress::default();

        let error = pipeline.import(&progress).await.unwrap_err();
        assert!(matches!(error, ImportError::SourceRead { .. }));
        let events = progress.events();
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("fail:") && event.contains("boom")),
            "a failing read keeps its failure visible: {events:?}"
        );
    }

    #[tokio::test]
    async fn decoder_error_propagates_and_stops_mapping() {
        let trace = Trace::default();
        let pipeline = pipeline(
            &trace,
            vec![record("a", "one"), record("bad", "two")],
            Some("bad"),
        )
        .unwrap();

        let error = pipeline.run(&NoProgress).await.unwrap_err();

        assert_eq!(
            error,
            ImportError::Decode {
                origin: "bad".into(),
                message: "bad record".into(),
            }
        );
        assert_eq!(*trace.lock(), ["read", "decode:a", "decode:bad"]);
    }

    #[tokio::test]
    async fn pipeline_rejects_undeclared_media_type_before_decoding() {
        let trace = Trace::default();
        let mut unsupported = record("payload.json", "{}");
        unsupported.content_type = "application/json".into();
        let pipeline = pipeline(&trace, vec![unsupported], None).unwrap();

        let error = pipeline.run(&NoProgress).await.unwrap_err();

        assert_eq!(
            error,
            ImportError::UnsupportedMediaType {
                origin: "payload.json".into(),
                content_type: "application/json".into(),
                accepted: vec!["text/plain".into()],
            }
        );
        assert_eq!(*trace.lock(), ["read"]);
    }

    #[test]
    fn pipeline_requires_an_input_media_type_declaration() {
        let trace = Trace::default();
        let read = capability(Effect::Read, "fixture");
        let mut descriptor = descriptor(vec![read]);
        descriptor.schema.input_media_types.clear();

        let result = ImportPipeline::new(
            descriptor,
            Box::new(FakeConnector {
                trace: trace.clone(),
                scope: "fixture".into(),
                records: Arc::new(Mutex::new(Vec::new())),
                error: None,
            }),
            Box::new(FakeDecoder {
                trace: trace.clone(),
                fail_at: None,
            }),
            Box::new(FakeMapper { trace }),
        );

        let Err(error) = result else {
            panic!("pipeline without an input media type must be rejected")
        };
        assert_eq!(
            error,
            ImportError::InvalidDescriptor {
                message: "connector-backed importer must declare at least one input media type"
                    .into(),
            }
        );
    }

    #[tokio::test]
    async fn pipeline_accepts_case_insensitive_media_type_with_parameters() {
        let trace = Trace::default();
        let mut parameterized = record("payload.txt", "one");
        parameterized.content_type = "Text/Plain; charset=utf-8".into();
        let pipeline = pipeline(&trace, vec![parameterized], None).unwrap();

        let loaded = pipeline.run(&NoProgress).await.unwrap();

        assert_eq!(loaded.graph.node_count(), 1);
        assert_eq!(
            *trace.lock(),
            ["read", "decode:payload.txt", "map"]
        );
    }

    #[tokio::test]
    async fn missing_exact_grant_denies_before_source_effect() {
        let trace = Trace::default();
        let pipeline = pipeline(&trace, vec![record("a", "one")], None).unwrap();
        let importer = HostedImporter::new(Box::new(pipeline), []).unwrap();

        let error = importer.import(&NoProgress).await.unwrap_err();

        assert_eq!(
            error,
            ImportError::CapabilityDenied {
                capability: capability(Effect::Read, "fixture"),
            }
        );
        assert!(trace.lock().is_empty());
    }

    #[test]
    fn declarations_do_not_grant_write_or_watch_authority() {
        let trace = Trace::default();
        let read = capability(Effect::Read, "fixture");
        let write = capability(Effect::Write, "fixture");
        let watch = capability(Effect::Watch, "fixture");
        let pipeline = ImportPipeline::new(
            descriptor(vec![read.clone(), write.clone(), watch.clone()])
                .with_watch(WatchPlan::Poll { interval_ms: 100 }),
            Box::new(FakeConnector {
                trace,
                scope: "fixture".into(),
                records: Arc::new(Mutex::new(Vec::new())),
                error: None,
            }),
            Box::new(FakeDecoder {
                trace: Trace::default(),
                fail_at: None,
            }),
            Box::new(FakeMapper {
                trace: Trace::default(),
            }),
        )
        .unwrap();
        let importer = HostedImporter::new(Box::new(pipeline), [read.clone()]).unwrap();

        assert!(importer.is_authorized(&read));
        assert!(!importer.is_authorized(&write));
        assert!(!importer.is_authorized(&watch));
    }

    #[test]
    fn scope_mismatch_is_not_a_grant() {
        let trace = Trace::default();
        let pipeline = pipeline(&trace, vec![record("a", "one")], None).unwrap();
        let result = HostedImporter::new(
            Box::new(pipeline),
            [capability(Effect::Read, "other-scope")],
        );

        let Err(error) = result else {
            panic!("scope-mismatched grant must be rejected")
        };
        assert_eq!(
            error,
            ImportError::CapabilityDenied {
                capability: capability(Effect::Read, "other-scope"),
            }
        );
        assert!(trace.lock().is_empty());
    }

    struct LegacyLoader;    impl Loader for LegacyLoader {
        fn name(&self) -> &str {
            "legacy"
        }

        fn schema(&self) -> ImporterSchema {
            test_schema()
        }

        fn load(&self) -> LoadResult {
            LoadResult {
                graph: VaultGraph::new(),
                search_documents: Vec::new(),
                unresolved: vec!["legacy diagnostic".into()],
            }
        }
    }

    #[tokio::test]
    async fn every_loader_has_async_importer_compatibility() {
        let loader = LegacyLoader;
        let descriptor = Importer::descriptor(&loader);
        let read = descriptor.capabilities[0].clone();
        let importer = HostedImporter::new(Box::new(loader), [read.clone()]).unwrap();
        let ImportOutcome::Loaded(loaded) = importer.import(&NoProgress).await.unwrap() else {
            panic!("compatibility loader import must load a fresh graph");
        };

        assert_eq!(loaded.unresolved, ["legacy diagnostic"]);
        assert_eq!(descriptor.id, "legacy");
        assert_eq!(descriptor.capabilities.len(), 1);
        assert_eq!(descriptor.capabilities[0].effect, Effect::Read);
        assert_eq!(descriptor.capabilities[0].transport, Transport::InMemory);
        assert!(importer.is_authorized(&read));
        assert!(!importer.is_authorized(&Capability::new(
            Effect::Write,
            Transport::InMemory,
            "legacy"
        )));
    }

    #[tokio::test]
    async fn shared_import_contract_harness_accepts_a_conformant_importer() {
        crate::testing::assert_import_contract(&LegacyLoader).await;
    }

    #[test]
    fn discovery_schema_v1_is_rejected() {
        let mut schema = test_schema();
        schema.schema_version = 1;
        let error = schema.validate().unwrap_err().to_string();
        assert!(
            error.contains("unsupported discovery schema version 1"),
            "{error}"
        );
    }

    #[test]
    fn discovery_schema_rejects_unknown_source_kinds() {
        for kind in ["", "Unknown", "github-enterprise"] {
            let mut schema = test_schema();
            schema.source_kind = kind.into();
            let error = schema.validate().unwrap_err().to_string();
            assert!(
                error.contains("source_kind"),
                "{kind}: {error}"
            );
        }
    }

    #[test]
    fn node_ids_must_match_the_declared_namespace() {
        let schema = test_schema();

        let namespaced_result = |node_id: &str, source_id: &str| {
            let mut graph = VaultGraph::new();
            graph.add_node(VaultNode {
                id: node_id.into(),
                meta: vault_data::NodeMeta {
                    source_id: source_id.into(),
                    title: "Node one".into(),
                    tags: vec!["fixture".into()],
                    ..Default::default()
                },
                ..Default::default()
            });
            LoadResult {
                graph,
                search_documents: vec![SearchDocument::new(node_id)
                    .with("id", node_id)
                    .with("title", "Node one")
                    .with("tags", json!(["fixture"]))],
                unresolved: Vec::new(),
            }
        };

        // Wrong kind prefix.
        let error = schema
            .validate_result(&namespaced_result("tvix:fixture:n1", "fixture"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("does not start with its namespace prefix"),
            "{error}"
        );

        // Empty local part.
        let error = schema
            .validate_result(&namespaced_result("generate:fixture:", "fixture"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid local id"), "{error}");

        // ':' in source_id can never produce an unambiguous namespace.
        let error = schema
            .validate_result(&namespaced_result("generate:a:b:n1", "a:b"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid source_id"), "{error}");
    }

    #[test]
    fn edge_endpoints_must_resolve_within_the_graph() {
        let schema = test_schema();
        let mut result = one_node_result(valid_document());
        result.graph.add_edge(vault_data::VaultEdge::new(N1, "generate:fixture:missing"));
        let error = schema.validate_result(&result).unwrap_err().to_string();
        assert!(
            error.contains("missing endpoint")
                && error.contains("generate:fixture:missing"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn no_progress_satisfies_import_progress_and_drives_a_pipeline() {
        // NoProgress must be usable as a trait object and accept every event
        // without effect, so a caller with no progress feed can pass it.
        let observer: &dyn ImportProgress = &NoProgress;
        let stage = observer.stage("decode");
        observer.advance(stage, Some(0.5), "halfway");
        observer.advance(stage, None, "indeterminate");
        observer.log("free-standing line");
        observer.finish(stage);
        observer.fail(observer.stage("other"), "ignored");

        // A full pipeline must run to completion when driven by NoProgress.
        let trace = Trace::default();
        let pipeline = pipeline(&trace, vec![record("a", "one")], None).unwrap();
        let loaded = pipeline.run(&NoProgress).await.unwrap();
        assert_eq!(loaded.graph.node_count(), 1);
    }
}
