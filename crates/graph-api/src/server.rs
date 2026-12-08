//! HTTP API. axum router + route handlers.
//
// Future: when split across machines, this server runs on luna; the Dioxus
// frontend (app/) is served from any static host and points its fetch URLs
// at this server via a --backend-url flag (not yet implemented).

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, put},
    Json, Router,
};
use prost::Message as ProstMessage;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::source_host::{DefaultSource, SourceHost, SourceSelection};
use crate::{
    attribute_resolver, proto,
    state::{AppState, ContentEncoding, GraphSnapshot},
};
use data_loader::{Capability, Effect, HostedImporter, Importer, Transport};
use graph_layouts::geometric::LensConfig;
use vault_data::color::PALETTE;

mod assets;

const JSON_CT: &str = "application/json";
const PROTOBUF_CT: &str = "application/x-protobuf";
const OCTET_CT: &str = "application/octet-stream";
const GRAPH_REVISION_HEADER: &str = "x-graph-revision";

fn importer_authorizes(
    importer: &HostedImporter,
    effect: Effect,
    transport: Transport,
    scope: &str,
) -> bool {
    let capability = Capability::new(effect, transport, scope);
    importer.is_authorized(&capability)
}

fn insert_graph_revision(headers: &mut HeaderMap, revision: u64) {
    headers.insert(
        GRAPH_REVISION_HEADER,
        HeaderValue::from_str(&revision.to_string()).expect("u64 is a valid header value"),
    );
}

/// Every API route EXCEPT the frontend asset routes (`/`, `/assets/*path`,
/// and the static fallback), without state or layers applied. Shared by
/// [`api_router`] and [`router`]. Read handlers take [`SourceSelection`] and
/// serve the caller's selected source; write/compute handlers take
/// [`DefaultSource`] and reject non-default selections with 400.
fn api_routes() -> Router<SourceHost> {
    Router::new()
        // App-state config presets (the instances-page import/export feature):
        // `/configs` lists shipped presets; `/configs/:name` returns one as YAML.
        .route("/configs", get(configs_list))
        .route("/configs/:name", get(config_get))
        .route(
            "/importers",
            get(importers_catalog).post(crate::importer_editor::importers_post),
        )
        .route(
            "/importers/:source_id/definition",
            get(crate::importer_editor::definition_get)
                .put(crate::importer_editor::definition_put),
        )
        .route("/importers/sources/:id/status", get(source_status))
        .route("/importers/sources/:id/progress", get(source_progress))
        .route(
            "/importers/sources/:id/retry",
            axum::routing::post(source_retry),
        )
        .route(
            "/importers/sources/:id/parameters",
            get(source_parameters),
        )
        .route(
            "/importers/:source_id/variables",
            get(crate::importer_editor::variables_get)
                .put(crate::importer_editor::variables_put),
        )
        .route("/graph/init", get(graph_init))
        .route("/graph/ids", get(graph_ids))
        .route("/graph/ids.bin", get(graph_ids_bin))
        .route("/graph/positions", get(graph_positions))
        .route("/graph/edges", get(graph_edges))
        .route("/graph/edge-kinds", get(graph_edge_kinds))
        .route("/graph/edge-kinds.bin", get(graph_edge_kinds_bin))
        .route("/graph/csr.bin", get(graph_csr_bin))
        .route("/graph/metrics/:name", get(graph_metric))
        .route("/graph/meta_summary", get(graph_meta_summary))
        .route("/graph/schema", get(graph_schema))
        .route("/graph/layout/stream", get(graph_layout_stream))
        // `*id` (wildcard) instead of `:id` so multi-segment ids like
        // `vault/shared/knowledge-base/...` match. The captured String
        // includes the full path tail without a leading slash.
        .route("/node/*id", get(node_meta))
        .route("/search", get(search))
        .route("/search/matches", get(search_matches))
        .route("/search/rich", get(search_rich))
        .route("/compute/health", get(compute_health))
        .route("/compute/engines", get(compute_engines))
        .route("/compute/layout", put(compute_layout_put))
        .route(
            "/compute/session",
            get(compute_session_get).put(compute_session_put),
        )
        .route(
            "/compute/initial-placement",
            put(compute_initial_placement_put),
        )
        // Self-assembly demo: synthesize a particle soup, host it as the active
        // graph, and push it to the compute worker so the geometric engine
        // assembles it (instead of the vault graph).
        .route("/compute/soup", axum::routing::post(compute_soup_post))
        .route("/vault/page", put(vault_page_put))
        .route("/generate", axum::routing::post(generate_post))
        .route("/progress", get(progress_poll))
        .route("/log/client", axum::routing::post(client_log_post))
}

/// The full API surface with state applied, WITHOUT the frontend asset
/// routes. This is the mountable form: the session-manager server nests one
/// of these per world under `/worlds/:name/` (worlds are constructed with
/// `assets_dir: None`, and the only asset-dependent handlers — `/`,
/// `/assets/*path`, the fallback, and the `/configs*` presets — either are
/// absent here or already gate on `assets_dir.is_some()`).
pub fn api_router(state: AppState) -> Router {
    api_router_with_host(SourceHost::default_only(state))
}

/// [`api_router`] with an explicit [`SourceHost`]: per-viewer source selection
/// is honored according to the host's switch config.
pub fn api_router_with_host(host: SourceHost) -> Router {
    api_routes()
        // Permissive CORS: same stance as `router` — see below.
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(host)
}

/// The standalone server router: the full API plus the frontend asset
/// routes (`/`, `/assets/*path`) and the static fallback. Behavior is
/// unchanged from before the `api_router` split.
pub fn router(state: AppState) -> Router {
    router_with_host(SourceHost::default_only(state))
}

/// [`router`] with an explicit [`SourceHost`]: per-viewer source selection
/// is honored according to the host's switch config.
pub fn router_with_host(host: SourceHost) -> Router {
    let mut router = api_routes();
    // Frontend dist (dev mode / standalone server): serve every static file —
    // the vendored Monaco tree under `/assets/vendor/...` and the root-level
    // bundles (`app.css`, `jump-cannon-ui{.js,_bg.wasm}`, `tvix-worker.js`,
    // `pest-worker.js`, `snippets/**`) — from disk. Wired as the router's
    // fallback service, so it only runs when no API route (or the explicit
    // `/` boot-shell route below) matched: API routes are never shadowed or
    // 404-hijacked, and with no assets dir configured the fallback is left
    // unset and unmatched paths 404 as before.
    if let Some(dist) = host.default_state().inner.assets_dir.clone() {
        // Explicit `GET /` server-renders the pre-WASM boot shell from the
        // caller's `jc_shell` cookie. An explicit route outranks the
        // `fallback_service` below, so ONLY the bare `/` request is
        // intercepted — index.html fetched by name and every other asset path
        // still flow through ServeDir's precompressed / 304 pipeline untouched.
        router = router
            .route("/", boot_shell_route(dist.clone()))
            .fallback_service(static_assets_router(dist));
    }
    router
        // Permissive CORS: the Dioxus/Tauri app (app/) loads from its own
        // origin (tauri dev server / tauri:// in release) and fetches this API
        // cross-origin. Consistent with the local-dev no-auth stance documented
        // on /vault/page below — revisit both together if this ever binds
        // beyond loopback. Layered last so it also covers the asset fallback.
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(host)
}

/// The frontend-dist static file service used as [`router_with_host`]'s
/// fallback. [`tower_http::services::ServeDir`] resolves each request against
/// `dist` literally — `/` yields `index.html`, nested paths like
/// `/assets/vendor/...` resolve as written — and enforces path-traversal
/// containment, so no crafted `..` request escapes the dist root.
/// `.precompressed_br()` / `.precompressed_gzip()` send a `foo.br` / `foo.gz`
/// sibling with the matching `Content-Encoding` when the request's
/// `Accept-Encoding` permits it, and fall back to the identity file when no
/// sibling exists (the `trunk watch` dev dist ships none). Dist files come
/// from the Nix store with epoch mtimes, so date validators (`Last-Modified` /
/// `If-Modified-Since`) are unusable there; [`assets::assets_service`] replaces
/// them with strong content-hash ETags (`If-None-Match` → 304, no
/// `Last-Modified` emitted), so a revalidation answers from content, never from
/// an epoch date.
///
/// Header policy, applied to every asset response via layers:
///   - `Vary: Accept-Encoding` — the body varies by the negotiated encoding, so
///     shared caches must key on it.
///   - `Cache-Control: no-cache` (equivalently `max-age=0, must-revalidate`) —
///     every asset name is stable rather than content-hashed (`app/Trunk.toml`
///     sets `filehash = false` because the app spawns workers at fixed URLs
///     such as `/tvix-worker.js`), so immutable caching would pin stale bytes.
///     `no-cache` lets the browser store the response but forces revalidation
///     before reuse; the validators above turn that revalidation into a 304
///     rather than a full multi-megabyte re-download.
fn static_assets_router(dist: std::path::PathBuf) -> Router {
    assets::assets_service(dist)
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::VARY,
            HeaderValue::from_static("accept-encoding"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        ))
}

// ─── Pre-WASM boot shell (`GET /`) ───────────────────────────────────────────
//
// A returning visitor's own panel layout is painted into the boot shell
// *before* the app WASM downloads, over a cold wasm cache, with no JavaScript.
// The app (app/ui/src/main.rs) mirrors its settled floating layout into the
// `jc_shell` cookie; this handler reads that cookie and rewrites the marked
// region of index.html with one absolutely-positioned frame per panel.
//
// Cookie value grammar (kept byte-for-byte identical to the writer in
// `app/ui/src/main.rs::serialize_shell_cookie`; the transport form is
// percent-encoded because the grammar's `;` and `,` are cookie delimiters):
//
//   v1;<mode>;<title>,<x>,<y>,<w>,<h>;<title>,<x>,<y>,<w>,<h>;…
//
//   - `v1`      literal version tag; any other prefix -> default shell.
//   - `<mode>`  `f` (floating) or `t` (tiling).
//   - `<title>` panel display title, `[A-Za-z0-9 _-]`, 1-24 chars.
//   - coords    non-negative integers ≤ 20000.
//   - only visible (non-minimized) panels, in z-order (bottom-first) so DOM
//     order matches the floating stack.
//   - at most 16 panels and 1024 bytes (decoded); larger -> rejected.

/// The `jc_shell` cookie name, shared with the app-side writer.
const SHELL_COOKIE_NAME: &str = "jc_shell";
/// Max accepted decoded cookie length. Matches the writer's truncation
/// ceiling; anything larger is a tampered or unknown-version value.
const SHELL_COOKIE_MAX_BYTES: usize = 1024;
/// Max panels the writer ever emits; a longer list is treated as malformed.
const SHELL_COOKIE_MAX_PANELS: usize = 16;
/// Upper bound on any single coordinate (matches the writer's clamp).
const SHELL_COORD_MAX: i64 = 20_000;
/// Max panel-title length in the grammar.
const SHELL_TITLE_MAX: usize = 24;
/// HTML-comment markers around the four static boot frames in index.html;
/// the region between them is what the cookie-driven frames replace.
const SHELL_FRAMES_OPEN: &str = "<!--panel-kit-boot-frames-->";
const SHELL_FRAMES_CLOSE: &str = "<!--/panel-kit-boot-frames-->";

/// One panel parsed from the cookie: a display title and an integer pixel rect.
struct ShellPanel {
    title: String,
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

/// Escape the five HTML-significant characters. The cookie title charset
/// (`[A-Za-z0-9 _-]`) already excludes every one of these, so a conformant
/// title is returned unchanged — but the cookie is untrusted input and this
/// escaper, not the upstream charset check, is the trusted boundary that
/// guarantees no cookie value can inject markup. Escape unconditionally.
fn shell_html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Parse one non-negative bounded integer coordinate. Rejects signs, decimals,
/// whitespace, and values above [`SHELL_COORD_MAX`].
fn parse_shell_coord(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i64 = s.parse().ok()?;
    (v <= SHELL_COORD_MAX).then_some(v)
}

/// Parse one `<title>,<x>,<y>,<w>,<h>` segment.
fn parse_shell_panel(seg: &str) -> Option<ShellPanel> {
    let mut f = seg.split(',');
    let title = f.next()?;
    if title.is_empty()
        || title.len() > SHELL_TITLE_MAX
        || !title
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-'))
    {
        return None;
    }
    let x = parse_shell_coord(f.next()?)?;
    let y = parse_shell_coord(f.next()?)?;
    let w = parse_shell_coord(f.next()?)?;
    let h = parse_shell_coord(f.next()?)?;
    // Exactly five fields — a sixth means a malformed segment.
    if f.next().is_some() {
        return None;
    }
    Some(ShellPanel {
        title: title.to_string(),
        x,
        y,
        w,
        h,
    })
}

/// Parse the decoded `jc_shell` value into the panels to render, or `None` on
/// ANY validation failure. Tiling mode (`t`) also returns `None`: tiling
/// geometry is derived from the live viewport at grid-layout time and is not
/// knowable server-side, so a tiling cookie falls back to the static default
/// shell rather than emitting the stored (pre-tiling) pixel rects.
fn parse_shell_cookie(value: &str) -> Option<Vec<ShellPanel>> {
    if value.len() > SHELL_COOKIE_MAX_BYTES {
        return None;
    }
    let mut parts = value.split(';');
    if parts.next()? != "v1" {
        return None;
    }
    match parts.next()? {
        "f" => {}
        _ => return None, // "t" (tiling) or any other mode -> default shell
    }
    let mut panels = Vec::new();
    for seg in parts {
        if panels.len() >= SHELL_COOKIE_MAX_PANELS {
            return None;
        }
        panels.push(parse_shell_panel(seg)?);
    }
    Some(panels)
}

/// Extract and percent-decode the `jc_shell` cookie from the request's Cookie
/// header(s). The app writes the value percent-encoded (its grammar's `;` and
/// `,` are cookie delimiters), so split on `;`, match the name, and decode the
/// remainder back to the grammar.
fn shell_cookie_value(headers: &HeaderMap) -> Option<String> {
    let prefix = format!("{SHELL_COOKIE_NAME}=");
    for hv in headers.get_all(header::COOKIE) {
        let Ok(text) = hv.to_str() else { continue };
        for pair in text.split(';') {
            if let Some(raw) = pair.trim().strip_prefix(&prefix) {
                return urlencoding::decode(raw).ok().map(|s| s.into_owned());
            }
        }
    }
    None
}

/// Rewrite the marked boot-frame region of `index` with one absolutely-
/// positioned frame per cookie panel. Returns `None` (caller serves the file
/// unchanged) when the markers are absent or malformed, or when index.html is
/// not valid UTF-8.
fn render_boot_shell(index: &[u8], panels: &[ShellPanel]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(index).ok()?;
    let open = text.find(SHELL_FRAMES_OPEN)?;
    let region_start = open + SHELL_FRAMES_OPEN.len();
    let close = text[region_start..].find(SHELL_FRAMES_CLOSE)? + region_start;

    let mut frames = String::new();
    for p in panels {
        let title = shell_html_escape(&p.title);
        // Same head / traffic-lights / title markup as the static shell, plus
        // the `-fixed` modifier that switches the frame to absolute
        // positioning at the cookie's page-relative rect.
        frames.push_str(&format!(
            "<div class=\"panel-kit-boot-panel panel-kit-boot-panel-fixed\" \
style=\"left:{}px;top:{}px;width:{}px;height:{}px\">\
<div class=\"panel-kit-boot-head\">\
<span class=\"panel-kit-boot-lights\"><i></i><i></i><i></i></span>\
<span class=\"panel-kit-boot-title-sm\">{}</span>\
</div></div>",
            p.x, p.y, p.w, p.h, title
        ));
    }

    let mut out = String::with_capacity(index.len() + frames.len());
    out.push_str(&text[..region_start]);
    out.push_str(&frames);
    out.push_str(&text[close..]);
    Some(out.into_bytes())
}

/// `GET /` handler core: read index.html, and — when a valid `jc_shell` cookie
/// is present — return it with the boot frames rewritten to the visitor's own
/// panel rects; otherwise return the file byte-for-byte so the static default
/// shell renders. The body is ~4 KB and cookie-dependent, so it is served
/// uncompressed with `Cache-Control: no-cache` and `Vary: Cookie`.
fn boot_shell_response(dist: &std::path::Path, headers: &HeaderMap) -> axum::response::Response {
    let Ok(index) = std::fs::read(dist.join("index.html")) else {
        // Same 404 posture as the ServeDir path when index.html is absent
        // (assets dir configured but the dist not built yet).
        return (StatusCode::NOT_FOUND, "index.html not found").into_response();
    };

    let rendered = shell_cookie_value(headers)
        .as_deref()
        .and_then(parse_shell_cookie)
        .and_then(|panels| render_boot_shell(&index, &panels));
    let body = rendered.unwrap_or(index);

    // `Html` sets `Content-Type: text/html; charset=utf-8`; the extra header
    // map only adds the cache/vary policy (distinct keys, no clobber).
    let mut out = HeaderMap::new();
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    // The body varies by the jc_shell cookie: shared caches must key on the
    // Cookie header so one visitor's shell is never served to another.
    out.insert(header::VARY, HeaderValue::from_static("cookie"));
    (out, axum::response::Html(body)).into_response()
}

/// The `GET /` route (boot shell). Generic over the router's state type so the
/// same wiring is used by [`router_with_host`] (state `SourceHost`) and the
/// tests (state `()`). The handler is stateless — it closes over the dist dir.
fn boot_shell_route<S>(dist: std::path::PathBuf) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(move |headers: HeaderMap| {
        let dist = dist.clone();
        async move { boot_shell_response(&dist, &headers) }
    })
}

/// Return the sanitized deployment source catalog. The response always
/// describes the deployment default (`selected`/`active`); per-viewer
/// selection never mutates those. The `runtimeSwitch` block is computed per
/// request from the caller's groups header.
async fn importers_catalog(
    State(host): State<SourceHost>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let snapshot = host.default_state().snapshot();
    Json(
        host.catalog()
            .response(&snapshot.source, &host.switch().status(&headers)),
    )
}

// --- Vault write endpoint ---
//
// PUT /vault/page  Body: { "path": "...", "body": "..." }
//
// `path` follows the vault-links convention (relative, no `.md` extension,
// matching `meta.path` in NodeMeta). `body` is the *body-only* markdown —
// the on-disk YAML frontmatter block (if any) is preserved verbatim. This
// keeps the editor's source surface focused on prose while frontmatter
// editing continues to flow through the chip strip surface. See the
// `page_viewer` module on the renderer side for the matching client.
//
// SECURITY: no authentication. The graph-api server is a local-dev tool
// (the README only documents `127.0.0.1` binding and no auth on /search,
// /node/:id, etc.). Adding auth here without doing it everywhere would be
// security theatre. The path-traversal guard below is the only line of
// defence; if this server ever binds to a non-loopback address, the
// auth story must be revisited *for every endpoint*, not just this one.

/// Cap on accepted write body. 5 MiB is well above any sane Obsidian
/// note (~50 KiB typical) but bounded enough that a runaway client
/// can't OOM the server.
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Deserialize)]
struct VaultPagePutReq {
    /// vault-links id convention: relative path without `.md` extension.
    path: String,
    /// New body content (frontmatter is NOT part of this — the on-disk
    /// frontmatter block is preserved verbatim).
    body: String,
}

#[derive(Serialize)]
struct VaultPagePutResp {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn put_err(status: StatusCode, msg: impl Into<String>) -> axum::response::Response {
    let msg = msg.into();
    tracing::warn!(error = %msg, "vault page put rejected");
    (
        status,
        Json(VaultPagePutResp {
            ok: false,
            error: Some(msg),
        }),
    )
        .into_response()
}

/// Validate the relative `path` before joining with the vault root.
///
/// Rejects:
///   - empty / whitespace-only
///   - absolute paths (`/foo`)
///   - any component that is `..` or contains a NUL byte
///   - windows drive letters (`C:\…`)
///
/// On success returns the absolute file path (`<vault_root>/<path>.md`).
/// Canonicalization is deferred to the caller — we canonicalize the
/// parent directory (which must exist) and verify the result still
/// starts with the canonicalized vault root.
fn resolve_vault_path(
    vault_root: &std::path::Path,
    rel: &str,
) -> Result<std::path::PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("path is empty".into());
    }
    if trimmed.contains('\0') {
        return Err("path contains NUL byte".into());
    }
    let p = std::path::Path::new(trimmed);
    if p.is_absolute() {
        return Err("path must be relative".into());
    }
    for comp in p.components() {
        use std::path::Component;
        match comp {
            Component::ParentDir => return Err("path contains `..`".into()),
            Component::Prefix(_) | Component::RootDir => {
                return Err("path must be relative".into());
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(vault_root.join(format!("{trimmed}.md")))
}

async fn vault_page_put(
    selection: DefaultSource,
    Json(req): Json<VaultPagePutReq>,
) -> axum::response::Response {
    let s = selection.0;
    let content_scope = s.inner.vault_root.to_string_lossy();
    let can_write = importer_authorizes(
        &s.inner.importer,
        Effect::ContentWrite,
        Transport::Filesystem,
        &content_scope,
    );
    if !can_write {
        return put_err(
            StatusCode::FORBIDDEN,
            "the active importer does not grant the Obsidian content-write effect",
        );
    }
    if req.body.len() > MAX_PAGE_BYTES {
        return put_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("body exceeds {MAX_PAGE_BYTES} bytes"),
        );
    }
    let vault_root = s.inner.vault_root.clone();
    let abs = match resolve_vault_path(&vault_root, &req.path) {
        Ok(p) => p,
        Err(e) => return put_err(StatusCode::BAD_REQUEST, e),
    };

    // Canonicalize the parent directory (it must exist for the path to
    // be a real vault page) and re-verify the prefix. Canonicalizing
    // the file itself would fail when writing to a brand-new path, but
    // for this endpoint the file must already exist (we don't create
    // new pages — there's no graph-side affordance for that yet).
    let canonical_root = match tokio::fs::canonicalize(&vault_root).await {
        Ok(p) => p,
        Err(e) => {
            return put_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("canonicalize vault_root: {e}"),
            )
        }
    };
    let parent = match abs.parent() {
        Some(p) => p.to_path_buf(),
        None => return put_err(StatusCode::BAD_REQUEST, "path has no parent"),
    };
    let canonical_parent = match tokio::fs::canonicalize(&parent).await {
        Ok(p) => p,
        Err(e) => {
            return put_err(
                StatusCode::BAD_REQUEST,
                format!("parent dir not found: {e}"),
            )
        }
    };
    if !canonical_parent.starts_with(&canonical_root) {
        return put_err(StatusCode::BAD_REQUEST, "resolved path escapes vault root");
    }
    let final_path = canonical_parent.join(abs.file_name().unwrap_or_default());

    // Read the existing file to preserve its YAML frontmatter block.
    // The wire format is *body only*; the on-disk file keeps whatever
    // frontmatter was already there. If the file is missing, we refuse
    // — page creation is not supported here.
    let existing = match tokio::fs::read_to_string(&final_path).await {
        Ok(s) => s,
        Err(e) => {
            return put_err(
                StatusCode::NOT_FOUND,
                format!("read {}: {e}", final_path.display()),
            )
        }
    };
    let frontmatter_block = extract_frontmatter_block(&existing);

    let mut new_contents = String::with_capacity(frontmatter_block.len() + req.body.len() + 1);
    new_contents.push_str(&frontmatter_block);
    // Ensure a single newline between frontmatter and body when a
    // frontmatter block exists and the new body doesn't already start
    // with one. When there's no frontmatter, just write the body
    // verbatim.
    if !frontmatter_block.is_empty() && !req.body.starts_with('\n') {
        new_contents.push('\n');
    }
    new_contents.push_str(&req.body);

    // Atomic write: write to `<file>.tmp` (same dir, so rename is atomic
    // on the same filesystem), then rename over the destination. If the
    // tmp write fails halfway through, the original file is untouched.
    let tmp_path = {
        let mut t = final_path.clone();
        let name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("page");
        t.set_file_name(format!(".{name}.tmp"));
        t
    };
    if let Err(e) = tokio::fs::write(&tmp_path, new_contents.as_bytes()).await {
        return put_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("write tmp {}: {e}", tmp_path.display()),
        );
    }
    if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
        // Best-effort cleanup of the tmp file so we don't leave detritus.
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return put_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("rename tmp -> {}: {e}", final_path.display()),
        );
    }
    tracing::info!(
        path = %final_path.display(),
        bytes = new_contents.len(),
        "vault page saved",
    );
    (
        StatusCode::OK,
        Json(VaultPagePutResp {
            ok: true,
            error: None,
        }),
    )
        .into_response()
}

// --- Generate (server-side tvix) endpoint ---
//
// POST /generate  Body: { "expr": "<nix>" }
//
// Evaluates a Nix generate-expression with `tvix_wasm::eval_graph` NATIVELY and
// returns the resulting `{ nodes, links }` graph JSON. This is the PRIMARY
// non-freeze path for the WASM renderer: the (potentially long) synchronous
// `eval_graph` runs here on a blocking server thread instead of on the browser's
// single egui thread, and the client calls it over async HTTP.
//
// Response (soft-error envelope, mirroring /vault/page):
//   { "ok": true,  "graph": { "nodes": [...], "links": [...] } }
//   { "ok": false, "error": "<eval error>" }
// Both are HTTP 200 — `ok` carries success; the client surfaces `error` inline.

/// Cap on the accepted expression source. A Nix generator is tiny (KiB); 1 MiB
/// is far above any sane authored expression while bounding a runaway client.
const MAX_GENERATE_EXPR_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct GeneratePostReq {
    /// The Nix expression to evaluate (must produce toGraphJSON's
    /// `{ nodes = [...]; links = [...] }` shape).
    expr: String,
    /// Optional deterministic seed accompanying the request. Nix evaluation
    /// is already deterministic, so today this is accepted for wire
    /// compatibility with the generate CLI's `--seed` and simply logged;
    /// absent defaults to the same behavior as seed 0.
    #[serde(default)]
    seed: Option<u64>,
}

#[derive(Serialize)]
struct GeneratePostResp {
    ok: bool,
    /// The evaluated graph as `{ nodes, links }` — present only on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    graph: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn generate_err(msg: impl Into<String>) -> axum::response::Response {
    let msg = msg.into();
    tracing::warn!(error = %msg, "generate eval failed");
    // Soft error: HTTP 200 with `ok:false` so the client surfaces the eval
    // message inline in the Generate panel exactly like the local path.
    Json(GeneratePostResp {
        ok: false,
        graph: None,
        error: Some(msg),
    })
    .into_response()
}

async fn generate_post(
    _selection: DefaultSource,
    Json(req): Json<GeneratePostReq>,
) -> axum::response::Response {
    if req.expr.len() > MAX_GENERATE_EXPR_BYTES {
        return generate_err(format!(
            "expression too large: {} bytes exceeds the {MAX_GENERATE_EXPR_BYTES} byte cap",
            req.expr.len()
        ));
    }

    // `tvix_wasm::eval_graph` is synchronous and CPU-bound (and uses non-Send
    // `Rc` internals), so run it on a blocking thread. Only the `expr` String
    // and the returned JSON cross the boundary — both are `Send`.
    if let Some(seed) = req.seed {
        tracing::debug!(seed, "generate request seed (tvix eval is deterministic)");
    }
    let expr = req.expr;
    let result = tokio::task::spawn_blocking(move || {
        tvix_wasm::eval_graph(&expr).map(|g| tvix_wasm::to_graph_json(&g))
    })
    .await;

    match result {
        Ok(Ok(graph_json)) => {
            // `graph_json` is already canonical `{ nodes, links }` JSON; embed it
            // as a value so the response is one well-formed JSON document.
            let graph: serde_json::Value = match serde_json::from_str(&graph_json) {
                Ok(v) => v,
                Err(e) => return generate_err(format!("internal: re-encode graph: {e}")),
            };
            Json(GeneratePostResp {
                ok: true,
                graph: Some(graph),
                error: None,
            })
            .into_response()
        }
        Ok(Err(eval_err)) => generate_err(eval_err),
        Err(join_err) => generate_err(format!("evaluation task failed: {join_err}")),
    }
}

/// Return the raw YAML frontmatter block (`---\n…---\n`) from `text`, or
/// the empty string when there is no leading frontmatter. The trailing
/// newline after the closing `---` IS included so callers can splice the
/// body directly after.
fn extract_frontmatter_block(text: &str) -> String {
    let rest = match text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    {
        Some(_) => text,
        None => return String::new(),
    };
    let after_open = rest
        .strip_prefix("---\n")
        .or_else(|| rest.strip_prefix("---\r\n"))
        .unwrap_or(rest);
    let consumed = rest.len() - after_open.len();
    if let Some(end) = find_fm_close(after_open) {
        // `end` is the byte offset (inside after_open) of the closing
        // `---` line. Include the closing marker + its trailing newline.
        let mut block_end = consumed + end + 3; // `---`
                                                // Account for the newline (or CRLF) after the closing fence.
        let tail = &rest[block_end..];
        if tail.starts_with("\r\n") {
            block_end += 2;
        } else if tail.starts_with('\n') {
            block_end += 1;
        }
        rest[..block_end].to_string()
    } else {
        String::new()
    }
}

/// Live status of the gRPC link to the `graph-compute` worker. The
/// renderer polls this to surface back-half liveness in the footer log
/// (the renderer's WS to *this* server stays connected even when the
/// downstream gRPC stream is dead, so without this signal a stalled
/// canvas reads as a frontend bug).
async fn compute_health(selection: DefaultSource) -> impl IntoResponse {
    let s = selection.0;
    let status = s.inner.compute_broker.status().await;
    axum::Json(status)
}

// --- client error telemetry ------------------------------------------------
//
// The Dioxus/Tauri app ships client-side failures (panel fetch errors, Rust
// panics via a panic hook) here so a deployed graph-api / session manager
// captures what its browsers actually hit — the alternative is asking users
// to paste webview console text. The client sends fire-and-forget, so the
// handler stays cheap: validate, truncate, log, 204. Lives in `api_routes`
// so the session-manager's per-world mounts inherit it.

/// Message cap: generous for panic strings, small enough that a looping
/// client can't fill the log volume.
const CLIENT_LOG_MAX_MESSAGE: usize = 4096;

#[derive(Debug, Deserialize)]
struct ClientLogEntry {
    /// "error" | "panic" | free-form; unknown levels are accepted and logged
    /// as-is so old servers don't reject newer clients.
    level: Option<String>,
    message: String,
    /// Structured extras (href, world, panel); logged verbatim.
    #[serde(default)]
    context: Option<serde_json::Value>,
}

fn validate_client_log(mut entry: ClientLogEntry) -> ClientLogEntry {
    if entry.message.chars().count() > CLIENT_LOG_MAX_MESSAGE {
        entry.message = entry.message.chars().take(CLIENT_LOG_MAX_MESSAGE).collect();
        entry.message.push_str("…[truncated]");
    }
    entry
}

async fn client_log_post(Json(entry): Json<ClientLogEntry>) -> StatusCode {
    let entry = validate_client_log(entry);
    let level = entry.level.as_deref().unwrap_or("error");
    match entry.context {
        Some(context) => tracing::warn!(
            target: "jump_cannon::client",
            level,
            context = %context,
            "{}",
            entry.message
        ),
        None => tracing::warn!(target: "jump_cannon::client", level, "{}", entry.message),
    }
    StatusCode::NO_CONTENT
}

/// `GET /compute/engines` (FROZEN CONTRACT). Enumerates the worker's
/// selectable layout engines (its `EngineRegistry`) via the broker's
/// one-shot `ListEngines` gRPC, plus the broker's currently-selected
/// engine as `active`. Degrades to `{ connected:false, active:"",
/// engines:[] }` (HTTP 200) when the broker is disabled or the worker is
/// unreachable — same graceful posture as `/compute/health`. So the
/// renderer's layout picker is engine-location agnostic.
async fn compute_engines(selection: DefaultSource) -> impl IntoResponse {
    let s = selection.0;
    let view = s.inner.compute_broker.list_engines().await;
    axum::Json(view)
}

/// `PUT /compute/layout` (FROZEN CONTRACT). Switches the active remote
/// layout engine: the broker stores the new selection, tears down the old
/// forwarder, and resubscribes so subsequent `/graph/layout/stream` frames
/// come from the newly-selected engine. Body:
/// `{ "layout_id": "fa2-bh", "params": { … } | null }`. Responds
/// `{ "ok": bool, "error": string|null }` (HTTP 200; `ok:false` on a
/// validation or dial failure rather than a non-200 status, mirroring
/// `/vault/page`'s soft-error envelope for the renderer).
#[derive(Deserialize)]
struct ComputeLayoutPutReq {
    layout_id: String,
    #[serde(default)]
    params: Option<serde_json::Value>,
    #[serde(default)]
    lens: Option<LensConfig>,
    #[serde(default)]
    expected_generation: Option<u64>,
}

#[derive(Serialize)]
struct ComputeLayoutPutResp {
    ok: bool,
    changed: bool,
    graph_revision: u64,
    selection_generation: u64,
    error: Option<String>,
}

fn resolve_remote_selection(
    layout_id: String,
    params: Option<serde_json::Value>,
    lens: Option<LensConfig>,
    snap: &crate::state::GraphSnapshot,
) -> Result<crate::compute_broker::RemoteLayout, String> {
    let mut selection = crate::compute_broker::RemoteLayout {
        layout_id: layout_id.clone(),
        params,
        ..Default::default()
    };
    let Some(lens) = lens else {
        return Ok(selection);
    };
    if layout_id != "geometric" && layout_id != "geometric-gpu" {
        return Err("lens is only valid for geometric layouts".into());
    }

    let (settings, attrs) = attribute_resolver::resolve(&lens, snap);
    let settings_json = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    selection.attributes = Some(attribute_resolver::encode_proto(attrs));
    if lens.use_multilevel {
        let multilevel = graph_compute::engines::MultilevelSettings {
            inner: layout_id,
            inner_params: settings_json,
            ..Default::default()
        };
        selection.layout_id = "multilevel".to_string();
        selection.params = Some(serde_json::to_value(multilevel).map_err(|e| e.to_string())?);
    } else {
        selection.params = Some(settings_json);
    }
    selection.lens = Some(lens);
    Ok(selection)
}

async fn compute_layout_put(
    selection: DefaultSource,
    Json(req): Json<ComputeLayoutPutReq>,
) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let graph_revision = snap.revision;
    let current_generation = s.inner.compute_broker.selection_state().await.generation;
    let layout_id = req.layout_id.trim().to_string();
    if layout_id.is_empty() {
        return axum::Json(ComputeLayoutPutResp {
            ok: false,
            changed: false,
            graph_revision,
            selection_generation: current_generation,
            error: Some("layout_id must be non-empty".into()),
        });
    }
    let selection = match resolve_remote_selection(layout_id, req.params, req.lens, &snap) {
        Ok(selection) => selection,
        Err(error) => {
            return axum::Json(ComputeLayoutPutResp {
                ok: false,
                changed: false,
                graph_revision,
                selection_generation: current_generation,
                error: Some(error),
            })
        }
    };
    match s
        .inner
        .compute_broker
        .reselect(selection, req.expected_generation)
        .await
    {
        Ok(update) => {
            // Auto-dispatch hook (design Q4): a successful reselect means a
            // remote/cluster engine was selected (local engines never reach
            // this endpoint — they run in the frontend). Fire-and-forget;
            // the response contract above is unchanged.
            if let Some(session) = &s.inner.gpu_session {
                session.auto_dispatch_if_parked();
            }
            axum::Json(ComputeLayoutPutResp {
                ok: true,
                changed: update.changed,
                graph_revision,
                selection_generation: update.generation,
                error: None,
            })
        }
        Err(e) => {
            tracing::warn!(error = %e, "compute layout reselect failed");
            let generation = s.inner.compute_broker.selection_state().await.generation;
            axum::Json(ComputeLayoutPutResp {
                ok: false,
                changed: false,
                graph_revision,
                selection_generation: generation,
                error: Some(e.to_string()),
            })
        }
    }
}

// --- GPU session endpoints ---
//
// `GET /compute/session` — HTTP 200 ALWAYS. Disabled (no controller — local
// dev, no template mounted, no kube client): exactly `{"enabled": false}` so
// the frontend hides the session console card. Enabled: the full
// `SessionStatus` shape (state machine, idle countdown, failure reason, and
// the broker status embedded as a sub-object).
//
// `PUT /compute/session` — body `{"action":"dispatch"|"park"}`; sets the
// in-memory desired state and returns immediately (the reconcile loop
// converges asynchronously; idempotent). Soft envelope, HTTP 200:
// `{ "ok": bool, "state": string|null, "error": string|null }`.

async fn compute_session_get(selection: DefaultSource) -> impl IntoResponse {
    let s = selection.0;
    match &s.inner.gpu_session {
        Some(session) => {
            let value = serde_json::to_value(session.status().await)
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "gpu session status serialization failed");
                    serde_json::json!({ "enabled": false })
                });
            axum::Json(value)
        }
        None => axum::Json(serde_json::json!({ "enabled": false })),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ComputeSessionAction {
    Dispatch,
    Park,
}

#[derive(Deserialize)]
struct ComputeSessionPutReq {
    action: ComputeSessionAction,
}

#[derive(Serialize)]
struct ComputeSessionPutResp {
    ok: bool,
    state: Option<String>,
    error: Option<String>,
}

async fn compute_session_put(
    selection: DefaultSource,
    Json(req): Json<ComputeSessionPutReq>,
) -> impl IntoResponse {
    let s = selection.0;
    let Some(session) = &s.inner.gpu_session else {
        return axum::Json(ComputeSessionPutResp {
            ok: false,
            state: None,
            error: Some(
                "gpu session feature is not enabled (no session template mounted)".into(),
            ),
        });
    };
    let desired = match req.action {
        ComputeSessionAction::Dispatch => crate::gpu_session::Desired::Running,
        ComputeSessionAction::Park => crate::gpu_session::Desired::Parked,
    };
    let state = session.set_desired(desired);
    axum::Json(ComputeSessionPutResp {
        ok: true,
        state: Some(state.as_str().to_string()),
        error: None,
    })
}

#[derive(Deserialize)]
struct InitialPlacementQuery {
    graph_revision: u64,
}#[derive(Serialize)]
struct InitialPlacementResp {
    ok: bool,
    n_nodes: u32,
    graph_revision: u64,
    selection_generation: u64,
    error: Option<String>,
}

fn validate_initial_positions(bytes: &[u8], n_nodes: usize) -> Result<(), String> {
    let expected = n_nodes
        .checked_mul(12)
        .ok_or_else(|| "position byte length overflow".to_string())?;
    if bytes.len() != expected {
        return Err(format!(
            "positions byte length {} != 12 * n_nodes ({expected})",
            bytes.len()
        ));
    }
    for (component, chunk) in bytes.chunks_exact(4).enumerate() {
        let value = f32::from_le_bytes(chunk.try_into().expect("four-byte chunk"));
        if !value.is_finite() {
            return Err(format!("position component {component} is not finite"));
        }
    }
    Ok(())
}

/// Replace the remote worker's initial positions for the current graph without
/// mutating the authoritative layout selection generation.
async fn compute_initial_placement_put(
    selection: DefaultSource,
    Query(query): Query<InitialPlacementQuery>,
    body: Bytes,
) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let selection_generation = s.inner.compute_broker.selection_state().await.generation;
    let response = |ok, n_nodes, graph_revision, selection_generation, error| {
        axum::Json(InitialPlacementResp {
            ok,
            n_nodes,
            graph_revision,
            selection_generation,
            error,
        })
    };
    if query.graph_revision == 0 || query.graph_revision != snap.revision {
        return response(
            false,
            0,
            snap.revision,
            selection_generation,
            Some(format!(
                "stale graph revision {}; current revision is {}",
                query.graph_revision, snap.revision
            )),
        );
    }
    let n_nodes = snap.graph.node_count();
    if n_nodes == 0 {
        return response(
            false,
            0,
            snap.revision,
            selection_generation,
            Some("graph has no nodes".into()),
        );
    }
    if let Err(error) = validate_initial_positions(&body, n_nodes) {
        return response(false, 0, snap.revision, selection_generation, Some(error));
    }
    // Recheck immediately before mutation; the Arc keeps the captured graph
    // coherent, while this guard prevents knowingly loading a stale snapshot.
    if s.snapshot().revision != snap.revision {
        return response(
            false,
            0,
            s.snapshot().revision,
            s.inner.compute_broker.selection_state().await.generation,
            Some("graph changed while validating initial placement".into()),
        );
    }

    let csr = snap.csr_bin().to_vec();
    let worker_n = match s
        .inner
        .compute_broker
        .load_graph(csr, body.to_vec(), snap.revision)
        .await
    {
        Ok(n) => n,
        Err(error) => {
            return response(
                false,
                0,
                snap.revision,
                s.inner.compute_broker.selection_state().await.generation,
                Some(format!("worker LoadGraph: {error}")),
            )
        }
    };

    let current_revision = s.snapshot().revision;
    if current_revision != snap.revision {
        // A reload won the race while LoadGraph was in flight. Restore the
        // current snapshot so the worker cannot remain on stale topology.
        push_graph_to_worker(&s).await;
        return response(
            false,
            0,
            current_revision,
            s.inner.compute_broker.selection_state().await.generation,
            Some("graph changed while applying initial placement; worker restore attempted".into()),
        );
    }
    if worker_n != n_nodes as u32 {
        return response(
            false,
            0,
            snap.revision,
            s.inner.compute_broker.selection_state().await.generation,
            Some(format!(
                "worker node count {worker_n} != expected {n_nodes}"
            )),
        );
    }
    response(
        true,
        worker_n,
        snap.revision,
        s.inner.compute_broker.selection_state().await.generation,
        None,
    )
}

// ─── /compute/soup — server-side particle-soup self-assembly demo ────────────
//
// Synthesizes a particle soup (n isolated nodes, zero edges), hosts it as
// graph-api's active graph (so the renderer fetches the soup's node set), and
// pushes it to the compute worker via the LoadGraph RPC + selects the geometric
// engine with a membrane regime — so the worker assembles the soup instead of
// the vault graph. No tvix, no JSON graph: the soup is synthesized natively and
// shipped as a binary CSR + positions blob, instant even at large n.

/// Upper bound on soup size — graph-api rebuilds a full GraphSnapshot (metrics)
/// per swap, so keep it sane. The demo runs at ~50k; this caps pathological
/// requests.
const MAX_SOUP_NODES: u32 = 1_000_000;

#[derive(Deserialize)]
struct ComputeSoupReq {
    /// Number of particles.
    n: u32,
    /// Half-extent of the initial scatter cube (default 40).
    #[serde(default)]
    radius: Option<f32>,
    /// Deterministic seed for the scatter (default 1).
    #[serde(default)]
    seed: Option<u64>,
    /// Self-assembly regime: "chains" | "sheet" (default) | "tube" | "vesicle".
    #[serde(default)]
    morphology: Option<String>,
}

#[derive(Serialize)]
struct ComputeSoupResp {
    ok: bool,
    n_nodes: u32,
    graph_revision: u64,
    selection_generation: u64,
    error: Option<String>,
}

/// Binary CSR (the LoadGraph DTO) for a soup of `n` isolated nodes:
/// `[u32 n][u32 0][u32×(n+1) offsets all 0][]` — no neighbors.
fn soup_csr_bytes(n: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 4 * (n as usize + 1));
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..=n {
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    out
}

/// Deterministic scattered seed positions in a cube of half-extent `radius`,
/// interleaved x,y,z f32 LE (the LoadGraph positions blob). xorshift so the same
/// (n, seed) always produces the same soup.
fn soup_positions_bytes(n: u32, radius: f32, seed: u64) -> Vec<u8> {
    let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut out = Vec::with_capacity(12 * n as usize);
    for _ in 0..n {
        for _ in 0..3 {
            let u = (next() % 2_000_001) as f32 / 1_000_000.0 - 1.0; // [-1, 1]
            out.extend_from_slice(&(u * radius).to_le_bytes());
        }
    }
    out
}

/// The validated membrane LensConfig for a `morphology`, mirroring the renderer's
/// `SelfAssemblyPreset::apply_to` (the single source of truth there; duplicated
/// here so the server can drive the demo without the renderer).
fn membrane_lens(morphology: &str) -> LensConfig {
    let mut c = LensConfig {
        use_gpu: true,
        bonding_enabled: true,
        exclusion_strength: 1.0,
        gravity: 0.05,
        r_bond: 1.1,
        r_break: 1.5,
        bond_stiffness: 0.4,
        bond_every: 4,
        well_depth: 2.5,
        well_width: 1.0,
        temperature: 0.2,
        default_max_valence: 3,
        default_bond_angle: 120.0,
        angle_stiffness: 0.3,
        anisotropy_strength: 1.0,
        gb_side_strength: 1.5,
        tilt_coupling_strength: 1.0,
        ..LensConfig::default()
    };
    match morphology {
        "chains" => {
            c.default_max_valence = 2;
            c.default_bond_angle = 180.0;
            c.angle_stiffness = 0.15;
            c.well_depth = 2.0;
            c.anisotropy_strength = 0.0;
            c.gb_side_strength = 0.0;
            c.tilt_coupling_strength = 0.0;
            c.gravity = 0.1;
        }
        "tube" => c.spont_curvature = 0.25,
        "vesicle" => {
            c.spont_curvature = 0.5;
            c.line_tension = 4.0;
        }
        _ => {} // "sheet" — the flat-bilayer base above.
    }
    c
}

async fn compute_soup_post(
    selection: DefaultSource,
    Json(req): Json<ComputeSoupReq>,
) -> impl IntoResponse {
    let s = selection.0;
    let initial_revision = s.snapshot().revision;
    let initial_generation = s.inner.compute_broker.selection_state().await.generation;
    let err = |msg: String, graph_revision: u64, selection_generation: u64| {
        axum::Json(ComputeSoupResp {
            ok: false,
            n_nodes: 0,
            graph_revision,
            selection_generation,
            error: Some(msg),
        })
    };
    let n = req.n;
    if n == 0 || n > MAX_SOUP_NODES {
        return err(
            format!("n must be in 1..={MAX_SOUP_NODES} (got {n})"),
            initial_revision,
            initial_generation,
        );
    }
    let radius = req.radius.unwrap_or(40.0);
    let seed = req.seed.unwrap_or(1);
    let morphology = req.morphology.as_deref().unwrap_or("sheet").to_string();

    // 1. Synthesize the soup snapshot, CSR, and initial positions off the async
    //    worker thread so large soups never stall Tokio.
    let (snapshot, csr, positions) = match tokio::task::spawn_blocking(move || {
        let soup_namespace =
            data_loader::identity::Namespace::new("generate", "compute-soup")
                .expect("the compute-soup namespace is valid");
        let mut vg = vault_data::VaultGraph::new();
        let mut search_documents = Vec::with_capacity(n as usize);
        for i in 0..n {
            let local = format!("s{i}");
            let id = soup_namespace
                .node_id(&local)
                .expect("ordinal soup local ids are valid");
            vg.add_node(vault_data::VaultNode {
                id: id.clone(),
                meta: vault_data::NodeMeta {
                    tags: vec!["particle".into()],
                    path: local.clone(),
                    doctype: Some("particle".into()),
                    ..vault_data::NodeMeta::new("compute-soup", local)
                },
                ..Default::default()
            });
            search_documents.push(
                data_loader::SearchDocument::new(&id)
                    .with("id", id)
                    .with("title", format!("s{i}"))
                    .with("tags", serde_json::json!(["particle"]))
                    .with("path", format!("s{i}"))
                    .with("type", "particle"),
            );
        }
        let schema = data_loader::ImporterSchema::new(
            "generate",
            vec![
                data_loader::DiscoveryField::new(
                    "id",
                    data_loader::DiscoveryFieldType::Keyword,
                    true,
                )
                .searchable(2),
                data_loader::DiscoveryField::new(
                    "title",
                    data_loader::DiscoveryFieldType::Text,
                    true,
                )
                .searchable(4)
                .snippet(),
                data_loader::DiscoveryField::new(
                    "tags",
                    data_loader::DiscoveryFieldType::KeywordList,
                    true,
                )
                .searchable(3)
                .facetable(),
                data_loader::DiscoveryField::new(
                    "path",
                    data_loader::DiscoveryFieldType::Keyword,
                    true,
                )
                .searchable(2),
                data_loader::DiscoveryField::new(
                    "type",
                    data_loader::DiscoveryFieldType::Keyword,
                    true,
                )
                .searchable(2)
                .facetable(),
            ],
            vec![data_loader::EdgeTypeSchema::directed(
                "bond",
                "Dynamic particle bond",
            )],
            data_loader::TagHierarchySchema::slash(),
        );
        let snapshot = crate::state::GraphSnapshot::build(
            vg,
            crate::state::SnapshotSource::new("compute-soup", "Compute soup", "1"),
            schema,
            search_documents,
            &data_loader::NoProgress,
        )
        .map_err(|error| format!("build soup snapshot: {error}"))?;
        let csr = soup_csr_bytes(n);
        let positions = soup_positions_bytes(n, radius, seed);
        Ok::<_, String>((snapshot, csr, positions))
    })
    .await
    {
        Ok(Ok(built)) => built,
        Ok(Err(msg)) => return err(msg, initial_revision, initial_generation),
        Err(join_err) => {
            return err(
                format!("build soup snapshot task failed: {join_err}"),
                initial_revision,
                initial_generation,
            )
        }
    };
    let graph_revision = snapshot.revision;

    // 2. Push the soup to the compute worker (binary CSR + positions) BEFORE
    //    hosting it as the active graph: when no worker is reachable (e.g. a
    //    parked on-demand GPU session leaves the compute Service with zero
    //    endpoints) the request must fail without clobbering the current
    //    snapshot.
    let worker_n = match s
        .inner
        .compute_broker
        .load_graph(csr, positions, graph_revision)
        .await
    {
        Ok(wn) => wn,
        Err(e) => {
            return err(
                format!(
                    "worker LoadGraph: {e} \
                     (no reachable compute worker — dispatch a GPU session first)"
                ),
                initial_revision,
                initial_generation,
            )
        }
    };
    if worker_n != n {
        return err(
            format!("worker node count {worker_n} != requested {n}"),
            initial_revision,
            initial_generation,
        );
    }

    // 3. The worker accepted the soup: host it as the active graph so the
    //    renderer fetches its node set (matching the streamed positions).
    s.inner.snapshot.store(std::sync::Arc::new(snapshot));

    // 4. Select the geometric (GPU) engine with the membrane regime so the worker
    //    assembles the soup. The renderer's WS lens would also drive this, but
    //    setting it here makes the demo assemble the moment the soup loads.
    let params = serde_json::to_value(membrane_lens(&morphology)).ok();
    let selection = crate::compute_broker::RemoteLayout {
        layout_id: "geometric-gpu".to_string(),
        params,
        ..Default::default()
    };
    let update = match s.inner.compute_broker.reselect(selection, None).await {
        Ok(update) => update,
        Err(e) => {
            return err(
                format!("select geometric engine: {e}"),
                graph_revision,
                s.inner.compute_broker.selection_state().await.generation,
            )
        }
    };

    tracing::info!(n, morphology, "compute/soup: hosting + assembling a soup");
    axum::Json(ComputeSoupResp {
        ok: true,
        n_nodes: n,
        graph_revision,
        selection_generation: update.generation,
        error: None,
    })
}

/// `GET /progress?since=<seq>` — tail of the server-side progress event
/// log. The renderer polls this every ~250ms while it has any in-flight
/// task and folds the events into its `Progress` sink (same enum, same
/// footer UI). See `crate::progress` for the wire shape.
#[derive(serde::Deserialize)]
struct ProgressQuery {
    #[serde(default)]
    since: Option<u64>,
}

async fn progress_poll(
    State(host): State<SourceHost>,
    headers: HeaderMap,
    Query(p): Query<ProgressQuery>,
) -> impl IntoResponse {
    // Never resolves through a build: a selected source under construction
    // serves its live build log so the client can watch stages while the
    // graph fetch itself reports 202 + Retry-After. The canonical selection
    // rides the source header; an absent/empty value serves the default.
    let requested = headers
        .get(crate::source_host::SOURCE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match host.progress(requested, p.since.unwrap_or(0), &headers) {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct SourceProgressQuery {
    since: Option<u64>,
}

/// `GET /importers/sources/:id/status` — the selected alternate's build state.
/// Never blocks and never 503s: building, serving, failed, and idle all map to
/// one 200 JSON shape. 404 for an unknown id, 403 when the caller may not
/// select alternates.
async fn source_status(
    State(host): State<SourceHost>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match host.status(&id, &headers) {
        Ok(report) => Json(report).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `GET /importers/sources/:id/progress?since=<seq>` — the alternate's own
/// progress-log tail (same shape as `/progress`), available while it builds,
/// serves, or after it fails. Never blocks.
async fn source_progress(
    State(host): State<SourceHost>,
    Path(id): Path<String>,
    Query(query): Query<SourceProgressQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match host.progress(&id, query.since.unwrap_or(0), &headers) {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `POST /importers/sources/:id/retry` — clear a cached failure and start a
/// fresh build. 200 with the building status, or 409 when the source is
/// already building or serving.
async fn source_retry(
    State(host): State<SourceHost>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match host.retry(&id, &headers) {
        Ok(report) => Json(report).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `GET /importers/sources/:id/parameters` — the source's per-request parameter
/// pickers, running any live discovery (bounded) and falling back to the static
/// `values` on error. Cached per source for 60s. 404 for an unknown id, 403
/// when the caller may not select alternates.
async fn source_parameters(
    State(host): State<SourceHost>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    match host.parameters(&id, &headers).await {
        Ok(report) => Json(report).into_response(),
        Err(error) => error.into_response(),
    }
}

// --- App-state config presets -------------------------------------------------
//
// These endpoints let the dev-server ship named preset configs so a user can
// load a known configuration (and share `?config=<name>` links). Presets are
// optional: the endpoints 404 unless a `configs/` dir exists adjacent to the
// assets dir's parent (resolved as `<assets-dir>/../../configs`). The egui-era
// preset YAMLs were deleted with the old renderer crate; drop new YAMLs in
// such a dir to re-enable. Only available when assets are served from disk.

fn configs_dir(s: &AppState) -> Option<std::path::PathBuf> {
    let dist = s.inner.assets_dir.as_ref()?; // e.g. …/app/ui/dist
    Some(dist.parent()?.parent()?.join("configs"))
}

/// `GET /configs` → `[{ "name": "...", "description": "..." }, …]` (sorted).
/// Description is the file's first `# …` comment line, if any.
async fn configs_list(selection: SourceSelection) -> impl IntoResponse {
    let s = selection.0;
    let Some(dir) = configs_dir(&s) else {
        return (
            StatusCode::NOT_FOUND,
            "configs unavailable (not in dev mode)",
        )
            .into_response();
    };
    let mut items: Vec<serde_json::Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let Some(name) = p.file_stem().and_then(|x| x.to_str()) else {
                continue;
            };
            let description = std::fs::read_to_string(&p).ok().and_then(|c| {
                c.lines()
                    .find(|l| l.trim_start().starts_with("# "))
                    .map(|l| l.trim_start().trim_start_matches("# ").trim().to_string())
            });
            items.push(serde_json::json!({ "name": name, "description": description }));
        }
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(items).into_response()
}

/// `GET /configs/:name` → the preset's YAML (`name` without the `.yaml`).
async fn config_get(selection: SourceSelection, Path(name): Path<String>) -> impl IntoResponse {
    let s = selection.0;
    // Reject path traversal / nested paths.
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid config name").into_response();
    }
    let Some(dir) = configs_dir(&s) else {
        return (
            StatusCode::NOT_FOUND,
            "configs unavailable (not in dev mode)",
        )
            .into_response();
    };
    let path = dir.join(format!("{name}.yaml"));
    match std::fs::read_to_string(&path) {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/yaml"),
            )],
            body,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "no such config").into_response(),
    }
}

// --- Protobuf endpoints ---

/// JSON list of node ids in the same order as the `/graph/positions`,
/// `/graph/edges`, and `/graph/metrics/*` binary buffers. Lets the renderer
/// hand server-side string ids (vault paths) directly to Cosmograph and back
/// to `/node/:id` without a translation step.
async fn graph_ids(selection: SourceSelection, req_headers: HeaderMap) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    cached_graph_response(&req_headers, &snap, "ids_json", JSON_CT, snap.ids_json())
}

async fn graph_ids_bin(selection: SourceSelection, req_headers: HeaderMap) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    cached_graph_response(&req_headers, &snap, "ids_bin", OCTET_CT, snap.ids_bin())
}

async fn graph_init(selection: SourceSelection) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let g = &snap.graph;
    let palette: Vec<f32> = PALETTE.iter().flat_map(|rgb| rgb.iter().copied()).collect();
    let msg = proto::Init {
        n_nodes: g.node_count() as u32,
        n_edges: g.edge_count() as u32,
        num_communities: g.num_communities as u32,
        num_wcc: g.num_wcc as u32,
        palette,
        graph_revision: snap.revision,
    };
    proto_response(&msg)
}

fn derived_node_facts(
    schema: &data_loader::ImporterSchema,
    id: &str,
    title: &str,
    tags: &[String],
    path: &str,
    doctype: Option<&str>,
    frontmatter: &std::collections::HashMap<String, serde_json::Value>,
) -> Vec<proto::NodeFact> {
    schema
        .fields
        .iter()
        .filter_map(|field| {
            let value_json = match field.key.as_str() {
                "id" => serde_json::to_string(id).ok(),
                "title" if !title.is_empty() => serde_json::to_string(title).ok(),
                "tags" => serde_json::to_string(tags).ok(),
                "path" if !path.is_empty() => serde_json::to_string(path).ok(),
                "type" => doctype
                    .or_else(|| tags.first().map(String::as_str))
                    .and_then(|kind| serde_json::to_string(kind).ok()),
                key => frontmatter
                    .get(key)
                    .and_then(|value| serde_json::to_string(value).ok()),
            }?;
            Some(proto::NodeFact {
                key: field.key.clone(),
                value_json,
                field_type: field.field_type.as_str().to_owned(),
            })
        })
        .collect()
}

fn phase_zero_provenance(source_id: &str) -> proto::Provenance {
    proto::Provenance {
        source_id: source_id.to_owned(),
        transform_id: None,
        first_seen_run: None,
        last_changed_run: None,
        change: "unchanged".to_owned(),
        history_bounded: true,
    }
}

/// `/node/:id` lookup.
///
/// Primary path: serve from the in-memory `VaultGraph`. Many ids the renderer
/// renders (especially under `shared/knowledge-base/_ingested/...`) no longer
/// live in the in-memory graph because the ingest pipeline migrated those
/// documents into a Prisma-managed SQLite database. Returning 404 for those
/// caused a noisy stream of console errors and an empty modal.
///
/// Stub fallback: when the id is not in the graph, return a *minimal*
/// `NodeMeta` populated from the id alone (title = last path segment,
/// `doctype = "external"`). The renderer treats `doctype = "external"` as a
/// stub marker so it can render *something* useful instead of an error.
///
/// TODO(prisma): wire up an optional Prisma lookup *before* falling back to
/// the stub. Concrete next steps:
/// - Schema lives at:
///   `~/Repositories/schrodinger/nixstation/projects/ingest/prisma/schema.prisma`
///   (model `ObsidianDocument`, keyed on `vaultPath`).
/// - The dev SQLite file is at:
///   `~/Repositories/schrodinger/nixstation/projects/ingest/prisma/_dev.db`
///   Production likely uses the same `DATABASE_URL` env var convention as
///   the rest of the ingest pipeline.
/// - Add a `--prisma-url <sqlite-url>` flag (and matching `Prisma` field on
///   `AppStateInner`, populated at boot only when the flag is set) — keep
///   this *optional* so the existing in-memory-only path keeps working.
/// - Probably easiest to use `sqlx` (raw SQL against the small set of
///   columns we need: `vault_path`, `title`, `lifecycle`, plus the per-doc
///   join into `obsidian_documents_tags` for tags). `prisma-client-rust`
///   is the "match the schema" option but adds a build-time codegen step.
///   - On hit, populate `NodeMeta` with the real title/folder/tags from the
///     row and leave the metric fields at zero (no PageRank for nodes that
///     aren't in the layout graph).
async fn node_meta(selection: SourceSelection, Path(id): Path<String>) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let content_scope = s.inner.vault_root.to_string_lossy();
    let can_read_filesystem_content = importer_authorizes(
        &s.inner.importer,
        Effect::ContentRead,
        Transport::Filesystem,
        &content_scope,
    );
    let can_write_filesystem_content = importer_authorizes(
        &s.inner.importer,
        Effect::ContentWrite,
        Transport::Filesystem,
        &content_scope,
    );
    if let Some(node) = snap.graph.nodes.get(&id) {
        let offloaded = snap.search_index.stored_offloaded_fields(&id);
        let frontmatter: std::borrow::Cow<
            '_,
            std::collections::HashMap<String, serde_json::Value>,
        > = if offloaded.is_empty() {
            std::borrow::Cow::Borrowed(&node.meta.frontmatter)
        } else {
            let mut merged = node.meta.frontmatter.clone();
            for (key, value) in offloaded {
                merged
                    .entry(key)
                    .or_insert(serde_json::Value::String(value));
            }
            std::borrow::Cow::Owned(merged)
        };
        let frontmatter_json =
            serde_json::to_string(frontmatter.as_ref()).unwrap_or_else(|_| "{}".into());
        // Read the full markdown body from disk. We don't pre-load
        // every body into the in-memory graph (a 10k-node vault is
        // ~50MB of text), so this is a lazy per-request file read.
        // Strip the YAML frontmatter so the renderer doesn't render it
        // twice — it's already in `frontmatter_json`.
        let content_readable = node.meta.content_readable && can_read_filesystem_content;
        let content_writable = node.meta.content_writable && can_write_filesystem_content;
        // Prefer the importer's own body reader (e.g. OKF's per-source
        // `Importer::read_body`, which can fall back to the `description`
        // frontmatter when the markdown body is empty). Fall back to the
        // shared filesystem reader so importers that don't override
        // `read_body` keep their existing Obsidian-style contract.
        let body = if content_readable {
            s.inner
                .importer
                .read_body(&node.meta.path)
                .unwrap_or_else(|| read_body(&s.inner.vault_root, &node.meta.path))
        } else {
            String::new()
        };
        let facts = derived_node_facts(
            &snap.schema,
            &id,
            &node.meta.title,
            &node.meta.tags,
            &node.meta.path,
            node.meta.doctype.as_deref(),
            frontmatter.as_ref(),
        );
        let msg = proto::NodeMeta {
            id: id.clone(),
            title: node.meta.title.clone(),
            path: node.meta.path.clone(),
            folder: node.meta.folder.clone(),
            doctype: node.meta.doctype.clone(),
            tags: node.meta.tags.clone(),
            frontmatter_json,
            degree: node.metrics.degree as u32,
            indegree: node.metrics.indegree as u32,
            outdegree: node.metrics.outdegree as u32,
            pagerank: node.metrics.pagerank as f32,
            betweenness: node.metrics.betweenness as f32,
            kcore: node.metrics.kcore as u32,
            community: node.metrics.community as u32,
            wcc: node.metrics.wcc as u32,
            body,
            source_id: node.meta.source_id.clone(),
            content_type: node.meta.content_type.clone(),

            // Phase 0: energy/stability fields — computed by layout pass,
            // populated from the snapshot's NodeMetrics.
            node_energy: node.metrics.energy,
            node_energy_attractive: node.metrics.energy_attractive,
            node_energy_repulsive: node.metrics.energy_repulsive,
            stability_variance: node.metrics.stability_variance,
            stability_drift: node.metrics.stability_drift,
            anomaly_flag: node.metrics.anomaly_flag,
            content_readable,
            content_writable,
            facts,
            provenance: Some(phase_zero_provenance(&node.meta.source_id)),
        };
        return proto_response(&msg).into_response();
    }

    // Filesystem fallback: ids in the search index / Prisma DB but not in
    // the in-memory `VaultGraph` may still map to a real markdown file
    // under `vault_root`. Treat the leading `vault/` as a namespace prefix
    // and look for `<stripped>.md` on disk. Emits a real vault page
    // (doctype = None) rather than the `external` stub so the renderer's
    // editor opens normally.
    let stripped = id.strip_prefix("vault/").unwrap_or(&id);
    let candidate = s.inner.vault_root.join(format!("{stripped}.md"));
    if can_read_filesystem_content && candidate.is_file() {
        // Path-safety: canonicalize both sides and ensure the resolved
        // file stays inside the vault root. Defeats `..` escapes.
        let safe = match (candidate.canonicalize(), s.inner.vault_root.canonicalize()) {
            (Ok(c), Ok(root)) => c.starts_with(&root),
            _ => false,
        };
        if safe {
            let body = read_body(&s.inner.vault_root, stripped);
            let (folder, title) = match stripped.rsplit_once('/') {
                Some((f, t)) => (f.to_string(), t.to_string()),
                None => (String::new(), stripped.to_string()),
            };
            let path = format!("{stripped}.md");
            let tags = Vec::new();
            let frontmatter = std::collections::HashMap::new();
            let facts =
                derived_node_facts(&snap.schema, &id, &title, &tags, &path, None, &frontmatter);
            let msg = proto::NodeMeta {
                id: id.clone(),
                title,
                path,
                folder,
                // Not "external" — this is a real vault page that just
                // isn't in the layout graph.
                doctype: None,
                tags,
                frontmatter_json: "{}".into(),
                degree: 0,
                indegree: 0,
                outdegree: 0,
                pagerank: 0.0,
                betweenness: 0.0,
                kcore: 0,
                community: 0,
                wcc: 0,
                body,
                source_id: "obsidian".into(),
                content_type: Some("text/markdown".into()),
                // Phase 0: filesystem-only node has no layout pass.
                node_energy: None,
                node_energy_attractive: None,
                node_energy_repulsive: None,
                stability_variance: None,
                stability_drift: None,
                anomaly_flag: false,
                content_readable: true,
                content_writable: can_write_filesystem_content,
                facts,
                provenance: Some(phase_zero_provenance("obsidian")),
            };
            return proto_response(&msg).into_response();
        }
    }

    // Stub fallback. Best-effort title from the last path segment; folder is
    // everything before it. `doctype = "external"` is the stub marker.
    let (folder, title) = match id.rsplit_once('/') {
        Some((f, t)) => (f.to_string(), t.to_string()),
        None => (String::new(), id.clone()),
    };
    let path = id.clone();
    let doctype = Some("external".to_owned());
    let tags = Vec::new();
    let frontmatter = std::collections::HashMap::new();
    let facts = derived_node_facts(
        &snap.schema,
        &id,
        &title,
        &tags,
        &path,
        doctype.as_deref(),
        &frontmatter,
    );
    let msg = proto::NodeMeta {
        id: id.clone(),
        title,
        path,
        folder,
        doctype,
        tags,
        frontmatter_json: "{}".into(),
        degree: 0,
        indegree: 0,
        outdegree: 0,
        pagerank: 0.0,
        betweenness: 0.0,
        kcore: 0,
        community: 0,
        wcc: 0,
        // External nodes have no corresponding markdown file in the
        // vault, so no body is available. The renderer falls back to
        // displaying just metadata.
        body: String::new(),
        source_id: String::new(),
        content_type: None,
        // Phase 0: stub node has no layout pass.
        node_energy: None,
        node_energy_attractive: None,
        node_energy_repulsive: None,
        stability_variance: None,
        stability_drift: None,
        anomaly_flag: false,
        content_readable: false,
        content_writable: false,
        facts,
        provenance: Some(phase_zero_provenance("")),
    };
    proto_response(&msg).into_response()
}

/// Lazily read a note's markdown body from disk. `path_id` is the
/// vault-links convention (relative path *without* `.md` extension).
/// Frontmatter is stripped — the renderer already has it via
/// `frontmatter_json`. Returns the empty string on any failure (missing
/// file, IO error) rather than propagating an error: the caller treats
/// "no body" as a soft fallback.
fn read_body(vault_root: &std::path::Path, path_id: &str) -> String {
    let abs = vault_root.join(format!("{path_id}.md"));
    let raw = match std::fs::read_to_string(&abs) {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(path = %abs.display(), error = %e, "body read failed");
            return String::new();
        }
    };
    // Strip leading `---\n…\n---` YAML frontmatter. Same shape as the
    // splitter in vault-links/src/parser.rs but inline here so we don't
    // pull in that crate just for the strip.
    let rest = match raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    {
        Some(r) => r,
        None => return raw,
    };
    if let Some(end) = find_fm_close(rest) {
        let after = &rest[end..];
        let after = after
            .strip_prefix("---\n")
            .or_else(|| after.strip_prefix("---\r\n"))
            .or_else(|| after.strip_prefix("---"))
            .unwrap_or(after);
        return after.trim_start_matches('\n').to_string();
    }
    raw
}

fn find_fm_close(s: &str) -> Option<usize> {
    let mut start = 0;
    while start < s.len() {
        let line_end = s[start..].find('\n').map(|i| start + i).unwrap_or(s.len());
        let line = s[start..line_end].trim_end_matches('\r');
        if line == "---" {
            return Some(start);
        }
        start = line_end + 1;
    }
    None
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
    #[serde(default)]
    limit: Option<u32>,
}

/// `GET /search/rich?q=…` — full-text search with highlighted body snippets.
///
/// Queries the active importer's validated discovery projection with BM25 and
/// Tantivy's query syntax. The JSON result includes optional match-highlighted
/// HTML snippets only from fields that the importer declared snippet-capable.
async fn search_rich(
    selection: SourceSelection,
    Query(p): Query<SearchParams>,
) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let limit = p.limit.unwrap_or(50).min(5_000) as usize;
    let query = p.q;
    match tokio::task::spawn_blocking(move || snap.search_index.search(&query, limit, true)).await {
        Ok(Ok(results)) => Json(serde_json::json!({
            "total": results.total,
            "results": results.hits.into_iter().map(|hit| serde_json::json!({
                "id": hit.id,
                "score": hit.score,
                "snippet": hit.snippet,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(join_err) => (StatusCode::INTERNAL_SERVER_ERROR, join_err.to_string()).into_response(),
    }
}

async fn search(selection: SourceSelection, Query(p): Query<SearchParams>) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let limit = p.limit.unwrap_or(50).min(5_000) as usize;
    let query = p.q;
    match tokio::task::spawn_blocking(move || snap.search_index.search(&query, limit, false)).await
    {
        Ok(Ok(results)) => {
            let msg = proto::SearchResults {
                total: results.total.min(u32::MAX as usize) as u32,
                ids: results.hits.into_iter().map(|hit| hit.id).collect(),
            };
            proto_response(&msg).into_response()
        }
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(join_err) => (StatusCode::INTERNAL_SERVER_ERROR, join_err.to_string()).into_response(),
    }
}

/// `GET /search/matches?q=…` — every matching node as a dense-index buffer.
///
/// Unlike the ranked search endpoints, this is a set-valued primitive for the
/// visual filter evaluator: it never accepts a client limit and is bounded by
/// the number of nodes in the exact snapshot advertised by the response.
async fn search_matches(
    selection: SourceSelection,
    Query(p): Query<SearchParams>,
) -> axum::response::Response {
    let s = selection.0;
    let snap = s.snapshot();
    let revision = snap.revision;
    let query = p.q;
    let indices = match tokio::task::spawn_blocking(move || {
        snap.search_index.search_match_indices(&query)
    })
    .await
    {
        Ok(Ok(indices)) => indices,
        Ok(Err(error)) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(join_err) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, join_err.to_string()).into_response()
        }
    };

    let mut bytes = Vec::with_capacity(indices.len() * std::mem::size_of::<u32>());
    for index in indices {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(OCTET_CT));
    insert_graph_revision(&mut headers, revision);
    (StatusCode::OK, headers, bytes).into_response()
}

async fn graph_schema(selection: SourceSelection) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    Json(serde_json::json!({
        "graph_revision": snap.revision,
        "source": {
            "id": snap.source.id,
            "name": snap.source.name,
            "version": snap.source.version,
        },
        "schema": snap.schema,
    }))
}

fn proto_response<M: ProstMessage>(msg: &M) -> impl IntoResponse {
    let mut buf = Vec::with_capacity(msg.encoded_len());
    msg.encode(&mut buf).expect("encode");
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(PROTOBUF_CT));
    (StatusCode::OK, headers, buf)
}

// --- Binary endpoints (raw little-endian buffers for hot-path bulk data) ---

async fn graph_positions(
    selection: SourceSelection,
    req_headers: HeaderMap,
) -> impl IntoResponse {
    let s = selection.0;
    cached_binary_response(&req_headers, &s, "positions")
}

async fn graph_edges(selection: SourceSelection, req_headers: HeaderMap) -> impl IntoResponse {
    let s = selection.0;
    cached_binary_response(&req_headers, &s, "edges")
}

/// Edge kind palette for the snapshot: `{"graph_revision", "kinds": [...]}`.
/// `/graph/edge-kinds.bin` stores one little-endian `u16` per edge, in
/// `/graph/edges` order — `0` for an untyped edge, `k` for `kinds[k - 1]`.
/// Declared edge types lead the palette, so a kind keeps its index across
/// reloads; undeclared kinds the graph carries follow, sorted.
async fn graph_edge_kinds(selection: SourceSelection) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let mut headers = HeaderMap::new();
    insert_graph_revision(&mut headers, snap.revision);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (
        headers,
        Json(serde_json::json!({
            "graph_revision": snap.revision,
            "kinds": snap.edge_kind_palette,
        })),
    )
}

async fn graph_edge_kinds_bin(
    selection: SourceSelection,
    req_headers: HeaderMap,
) -> impl IntoResponse {
    let s = selection.0;
    cached_binary_response(&req_headers, &s, "edge_kinds")
}

/// Symmetrized CSR adjacency export consumed by `graph-compute`. Format is
/// little-endian:
/// `[u32 n_nodes][u32 n_edges][u32 × (n_nodes+1) offsets][u32 × n_edges neighbors]`.
/// Cached per `GraphSnapshot`; returns 503 if the in-memory graph is empty.
async fn graph_csr_bin(
    selection: SourceSelection,
    req_headers: HeaderMap,
) -> axum::response::Response {
    let s = selection.0;
    let snap = s.snapshot();
    if snap.graph.nodes.is_empty() {
        return (StatusCode::SERVICE_UNAVAILABLE, "graph not loaded").into_response();
    }
    cached_graph_response(&req_headers, &snap, "csr_bin", OCTET_CT, snap.csr_bin())
}

/// Push the active vault snapshot to the compute worker: binary CSR +
/// a seeded random-ball position seed (the worker just needs a
/// non-degenerate start; the engines move on from it immediately).
///
/// Called on broker connect (main.rs) and after every watcher reload —
/// without this the worker keeps simulating whatever graph it booted with
/// (the 1024-node demo unless `GRAPH_COMPUTE_GRAPH_PATH` was set), so every
/// remote engine streams frames for the wrong node set and attribute-sized
/// engines (geometric lens `node_class`) fail init outright.
pub async fn push_graph_to_worker(state: &AppState) {
    // Gate on a configured URL only — LoadGraph dials its own one-shot
    // client, so it must NOT wait for the subscribe stream: a worker wedged
    // on an inconsistent graph fails every subscribe, and this push is
    // exactly what un-wedges it.
    if !state.inner.compute_broker.is_configured().await {
        return;
    }
    let snap = state.inner.snapshot.load_full();
    let n = snap.graph.nodes.len() as u32;
    if n == 0 {
        return;
    }
    let csr = snap.csr_bin().to_vec();
    // No position seed: the worker ring-seeds as a placeholder and every
    // engine re-seeds itself on Subscribe per its own seed_mode — which the
    // Layout panel's dynamic seed config selects through the stream params.
    // Pushing a hardcoded ball here would shadow that machinery.
    match state
        .inner
        .compute_broker
        .load_graph(csr, Vec::new(), snap.revision)
        .await
    {
        Ok(worker_n) => {
            tracing::info!(n, worker_n, "pushed vault graph to compute worker");
        }
        Err(e) => tracing::warn!(n, "vault graph push to compute worker failed: {e}"),
    }
}

async fn graph_metric(
    selection: SourceSelection,
    req_headers: HeaderMap,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let s = selection.0;
    cached_binary_response(&req_headers, &s, &name)
}

/// Returns a per-field inverted index for exactly the fields the active
/// importer declares facetable, served zero-copy from `binary_cache["meta_summary"]`.
async fn graph_meta_summary(
    selection: SourceSelection,
    req_headers: HeaderMap,
) -> impl IntoResponse {
    let s = selection.0;
    let snap = s.snapshot();
    let Some(buf) = snap.binary_cache.get("meta_summary").cloned() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "snapshot is missing its schema-derived facet summary",
        )
            .into_response();
    };
    cached_graph_response(&req_headers, &snap, "meta_summary", PROTOBUF_CT, buf)
}

/// Walk the graph once and build a [`proto::MetaSummary`]. The frontend
/// uses this CSR-style payload (sorted node-idx vecs per (field, value)
/// bucket) to compute filter intersections without per-click round-trips.
pub fn build_meta_summary_bytes(
    graph: &vault_data::VaultGraph,
    schema: &data_loader::ImporterSchema,
    documents: &[data_loader::SearchDocument],
) -> Result<Vec<u8>, data_loader::ImportError> {
    use std::collections::BTreeMap;

    const MAX_FACET_BUCKETS: usize = 1_000_000;
    const MAX_FACET_MEMBERSHIPS: usize = 20_000_000;

    // Field name -> value -> sorted Vec<node_idx>.
    let mut idx: BTreeMap<String, BTreeMap<String, Vec<u32>>> = BTreeMap::new();
    let mut bucket_count = 0usize;
    let mut membership_count = 0usize;
    fn push(
        idx: &mut BTreeMap<String, BTreeMap<String, Vec<u32>>>,
        bucket_count: &mut usize,
        membership_count: &mut usize,
        field: &str,
        value: &str,
        node: u32,
    ) -> Result<(), data_loader::ImportError> {
        let v = value.trim();
        if v.is_empty() {
            return Ok(());
        }
        let new_bucket = idx.get(field).is_none_or(|values| !values.contains_key(v));
        let next_buckets = bucket_count.saturating_add(usize::from(new_bucket));
        let next_memberships = membership_count.saturating_add(1);
        if next_buckets > MAX_FACET_BUCKETS || next_memberships > MAX_FACET_MEMBERSHIPS {
            return Err(data_loader::ImportError::Map {
                message: format!(
                    "facet summary exceeds limits: {next_buckets} buckets / {next_memberships} memberships"
                ),
            });
        }
        idx.entry(field.to_string())
            .or_default()
            .entry(v.to_string())
            .or_default()
            .push(node);
        *bucket_count = next_buckets;
        *membership_count = next_memberships;
        Ok(())
    }

    let fields: std::collections::HashMap<&str, &data_loader::DiscoveryField> = schema
        .facetable_fields()
        .map(|field| (field.key.as_str(), field))
        .collect();
    for document in documents {
        let Some(node_index) = graph.nodes.get_index_of(&document.node_id) else {
            return Err(data_loader::ImportError::Map {
                message: format!(
                    "facet document references unknown node {:?}",
                    document.node_id
                ),
            });
        };
        let ni = node_index as u32;
        for (key, field) in &fields {
            let value = document.fields.get(*key).or(field.default_value.as_ref());
            let Some(value) = value else { continue };
            match field.field_type {
                data_loader::DiscoveryFieldType::Keyword
                | data_loader::DiscoveryFieldType::Date
                | data_loader::DiscoveryFieldType::Url => {
                    if let Some(value) = value.as_str() {
                        push(
                            &mut idx,
                            &mut bucket_count,
                            &mut membership_count,
                            key,
                            value,
                            ni,
                        )?;
                    }
                }
                data_loader::DiscoveryFieldType::KeywordList => {
                    for value in value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                    {
                        push(
                            &mut idx,
                            &mut bucket_count,
                            &mut membership_count,
                            key,
                            value,
                            ni,
                        )?;
                    }
                }
                data_loader::DiscoveryFieldType::Number
                | data_loader::DiscoveryFieldType::Boolean => {
                    push(
                        &mut idx,
                        &mut bucket_count,
                        &mut membership_count,
                        key,
                        &value.to_string(),
                        ni,
                    )?;
                }
                data_loader::DiscoveryFieldType::Text => {
                    unreachable!("schema validation rejects facetable free-text fields")
                }
            }
        }
    }

    let mut fields: Vec<String> = Vec::with_capacity(idx.len());
    let mut buckets: Vec<proto::FieldBucket> = Vec::with_capacity(bucket_count);
    for (fi, (field, vmap)) in idx.into_iter().enumerate() {
        fields.push(field);
        let fi = fi as u32;
        for (value, mut node_idx) in vmap {
            node_idx.sort_unstable();
            node_idx.dedup();
            buckets.push(proto::FieldBucket {
                field_idx: fi,
                value,
                node_idx,
            });
        }
    }
    let msg = proto::MetaSummary { fields, buckets };
    let mut buf = Vec::with_capacity(msg.encoded_len());
    msg.encode(&mut buf).expect("encode meta_summary");
    Ok(buf)
}

/// Look up a precomputed buffer in `AppState::binary_cache` and serve it
/// with `Cache-Control: max-age=…, immutable`. Bytes are an `Arc<[u8]>`
/// so the response shares the buffer with the cache — no copy. The
/// graph is immutable for the server's lifetime, so a long max-age is
/// safe; `immutable` tells the browser not to revalidate on refresh.
// --- Layout streaming (Phase 1 of the distributed-compute plan) -------------
//
// Subscribes to the configured graph-compute worker and forwards every
// PositionDelta to the WebSocket as a single binary frame:
//
//   [u64 graph revision][u64 selection generation][u64 frame number]
//   [u32 n_nodes][raw f32 LE positions...]
//
// The WASM client reuses the same `positions` byte layout that
// `/graph/positions` already serves, so the renderer's existing buffer-update
// path can ingest these frames once a stream-consumer lands. WebTransport
// upgrade is a Phase 4 deliverable; WebSocket is the contained Phase 1 choice.
#[derive(Deserialize)]
struct LayoutStreamQuery {
    graph_revision: u64,
    selection_generation: u64,
}

fn validate_layout_stream_session(
    query: &LayoutStreamQuery,
    graph_revision: u64,
    selection_generation: u64,
) -> Result<(), String> {
    if query.graph_revision == 0 || query.graph_revision != graph_revision {
        return Err(format!(
            "stale graph revision {}; current revision is {graph_revision}",
            query.graph_revision
        ));
    }
    if query.selection_generation == 0 || query.selection_generation != selection_generation {
        return Err(format!(
            "stale selection generation {}; current generation is {selection_generation}",
            query.selection_generation
        ));
    }
    Ok(())
}

async fn graph_layout_stream(
    selection: SourceSelection,
    Query(query): Query<LayoutStreamQuery>,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let s = selection.0;
    let graph_revision = s.snapshot().revision;
    let sel = s.inner.compute_broker.selection_state().await;
    if let Err(error) = validate_layout_stream_session(&query, graph_revision, sel.generation) {
        return (StatusCode::CONFLICT, error).into_response();
    }

    let Some((rx, latest_frame)) = s.inner.compute_broker.subscribe().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "compute worker not connected",
        )
            .into_response();
    };
    // Created before the upgrade so a failed or abandoned upgrade still
    // releases the subscriber refcount.
    let guard = UnsubOnDrop(s.inner.compute_broker.clone());
    let generation = sel.generation;
    ws.on_upgrade(move |socket| {
        layout_stream_loop(
            socket,
            rx,
            latest_frame,
            graph_revision,
            generation,
            guard,
        )
    })
}

/// Releases one `/graph/layout/stream` subscriber (aborting the worker
/// Subscribe when it was the last) when dropped.
struct UnsubOnDrop(crate::compute_broker::ComputeBroker);

impl Drop for UnsubOnDrop {
    fn drop(&mut self) {
        let broker = self.0.clone();
        tokio::spawn(async move { broker.unsubscribe().await });
    }
}

async fn layout_stream_loop(
    mut socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<graph_compute::proto::PositionDelta>,
    latest_frame: Option<graph_compute::proto::PositionDelta>,
    graph_revision: u64,
    selection_generation: u64,
    _guard: UnsubOnDrop,
) {
    // Send the latest cached frame first so the subscriber sees the
    // current layout immediately.
    if let Some(frame) = latest_frame {
        if let Ok(buf) = encode_layout_frame(&frame, graph_revision, selection_generation) {
            if socket.send(Message::Binary(buf)).await.is_err() {
                return;
            }
        }
    }

    // Tick at the configured max FPS, skipping to newest on lag.
    let max_fps: f64 = std::env::var("JUMP_CANNON_LAYOUT_STREAM_MAX_FPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10.0);
    let period = std::time::Duration::from_secs_f64(1.0 / max_fps);
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Drain the receiver to the latest frame before each send. Socket reads
    // only detect a closed client, which a halted worker never reveals by send.
    loop {
        let first = tokio::select! {
            r = rx.recv() => r,
            m = socket.recv() => match m {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => continue,
            },
        };
        let mut frame = match first {
            Ok(f) => f,
            Err(RecvError::Lagged(n)) => {
                tracing::warn!(skipped = n, "ws subscriber lagged; skipping to newest");
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        loop {
            match rx.try_recv() {
                Ok(f) => frame = f,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                    tracing::warn!(skipped = n, "ws subscriber lagged; skipping to newest");
                }
                Err(_) => break,
            }
        }

        let Ok(buf) = encode_layout_frame(&frame, graph_revision, selection_generation) else {
            tracing::warn!(
                expected_revision = graph_revision,
                got_revision = frame.graph_revision,
                expected_generation = selection_generation,
                got_generation = frame.selection_generation,
                "closing stale layout stream"
            );
            return;
        };

        if socket.send(Message::Binary(buf)).await.is_err() {
            return;
        }

        tick.tick().await;
    }
}

/// Encode one browser layout frame.
///
/// Wire format (little-endian):
/// `[u64 graph_revision][u64 selection_generation][u64 frame]`
/// `[u32 n_nodes][raw xyz f32 positions]`.
/// Layout-stream body format after the 28-byte header: a `u32` format id,
/// per-axis `min` and `step` (`f32` x3 each), then `u16` xyz per node, decoded
/// as `min + q * step`. Half the bytes of raw `f32` xyz.
const LAYOUT_FRAME_FORMAT_Q16: u32 = 2;

fn encode_layout_frame(
    frame: &graph_compute::proto::PositionDelta,
    expected_revision: u64,
    expected_generation: u64,
) -> Result<Vec<u8>, ()> {
    if frame.graph_revision != expected_revision
        || frame.selection_generation != expected_generation
    {
        return Err(());
    }
    let n = frame.n_nodes as usize;
    if frame.positions.len() != n * 12 {
        return Err(());
    }
    let value = |i: usize| {
        let b = &frame.positions[i * 4..i * 4 + 4];
        f32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for i in 0..n * 3 {
        let v = value(i);
        if v.is_finite() {
            min[i % 3] = min[i % 3].min(v);
            max[i % 3] = max[i % 3].max(v);
        }
    }
    let mut step = [1.0f32; 3];
    for a in 0..3 {
        if !min[a].is_finite() {
            min[a] = 0.0;
        } else if max[a] > min[a] {
            step[a] = (max[a] - min[a]) / f32::from(u16::MAX);
        }
    }
    let mut buf = Vec::with_capacity(56 + n * 6);
    buf.extend_from_slice(&frame.graph_revision.to_le_bytes());
    buf.extend_from_slice(&frame.selection_generation.to_le_bytes());
    buf.extend_from_slice(&frame.frame.to_le_bytes());
    buf.extend_from_slice(&frame.n_nodes.to_le_bytes());
    buf.extend_from_slice(&LAYOUT_FRAME_FORMAT_Q16.to_le_bytes());
    for v in min.iter().chain(step.iter()) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for i in 0..n * 3 {
        let v = value(i);
        let q = if v.is_finite() {
            ((v - min[i % 3]) / step[i % 3]).round().clamp(0.0, f32::from(u16::MAX)) as u16
        } else {
            0
        };
        buf.extend_from_slice(&q.to_le_bytes());
    }
    Ok(buf)
}

fn cached_binary_response(
    req_headers: &HeaderMap,
    s: &AppState,
    key: &str,
) -> axum::response::Response {
    let snap = s.snapshot();
    let Some(buf) = snap.binary_cache.get(key).cloned() else {
        return (StatusCode::NOT_FOUND, "unknown buffer").into_response();
    };
    cached_graph_response(req_headers, &snap, key, OCTET_CT, buf)
}

/// Serve a snapshot-cached `/graph/*` buffer zero-copy with revision ETag
/// (`If-None-Match` -> 304) and `Accept-Encoding` compression (`zstd` / `gzip`).
fn cached_graph_response(
    req_headers: &HeaderMap,
    snap: &GraphSnapshot,
    cache_key: &str,
    content_type: &'static str,
    raw: Bytes,
) -> axum::response::Response {
    let etag = format!("\"rev-{}\"", snap.revision);
    let etag_val = HeaderValue::from_str(&etag).expect("revision etag is valid ASCII");

    if let Some(inm) = req_headers.get(header::IF_NONE_MATCH) {
        if if_none_match_matches(inm, &etag) {
            let mut headers = HeaderMap::new();
            headers.insert(header::ETAG, etag_val);
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            insert_graph_revision(&mut headers, snap.revision);
            return (StatusCode::NOT_MODIFIED, headers).into_response();
        }
    }

    let encoding = if raw.is_empty() {
        ContentEncoding::Identity
    } else {
        negotiate_encoding(req_headers)
    };
    let body = snap.encoded_buffer(cache_key, &raw, encoding);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::ETAG, etag_val);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    insert_graph_revision(&mut headers, snap.revision);
    match encoding {
        ContentEncoding::Identity => {}
        ContentEncoding::Gzip => {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        ContentEncoding::Zstd => {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        }
    }
    (StatusCode::OK, headers, body).into_response()
}

fn if_none_match_matches(header_value: &HeaderValue, etag: &str) -> bool {
    let list = header_value.to_str().unwrap_or_default();
    list.split(',')
        .map(str::trim)
        .map(|tag| tag.strip_prefix("W/").unwrap_or(tag))
        .any(|tag| tag == "*" || tag == etag)
}

/// Choose `zstd`, `gzip`, or `identity` per RFC 9110 `Accept-Encoding` q-values.
fn negotiate_encoding(req_headers: &HeaderMap) -> ContentEncoding {
    let mut zstd_q: Option<f32> = None;
    let mut gzip_q: Option<f32> = None;
    let mut wildcard_q: Option<f32> = None;

    for val in req_headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(s) = val.to_str() else { continue };
        for item in s.split(',') {
            let mut parts = item.splitn(2, ';');
            let Some(name) = parts.next().map(|n| n.trim().to_ascii_lowercase()) else {
                continue;
            };
            let q = parts
                .next()
                .and_then(|p| {
                    let p = p.trim();
                    p.strip_prefix("q=")
                        .or_else(|| p.strip_prefix("Q="))
                        .and_then(|v| v.trim().parse::<f32>().ok())
                })
                .unwrap_or(1.0);
            match name.as_str() {
                "zstd" => zstd_q = Some(q),
                "gzip" | "x-gzip" => gzip_q = Some(q),
                "*" => wildcard_q = Some(q),
                _ => {}
            }
        }
    }

    let z = zstd_q.or(wildcard_q).unwrap_or(0.0);
    let g = gzip_q.or(wildcard_q).unwrap_or(0.0);
    if z > 0.0 && z >= g {
        ContentEncoding::Zstd
    } else if g > 0.0 {
        ContentEncoding::Gzip
    } else {
        ContentEncoding::Identity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_frame_encodes_revision_prefixed_header() {
        let positions = [1.0_f32, -2.0, 3.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let frame = graph_compute::proto::PositionDelta {
            frame: 9,
            positions,
            n_nodes: 1,
            graph_revision: 42,
            selection_generation: 7,
        };

        let bytes = encode_layout_frame(&frame, 42, 7).expect("matching session");
        assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 42);
        assert_eq!(u64::from_le_bytes(bytes[8..16].try_into().unwrap()), 7);
        assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), 9);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), LAYOUT_FRAME_FORMAT_Q16);
        assert_eq!(bytes.len(), 56 + 6);
        assert!(encode_layout_frame(&frame, 41, 7).is_err());
        assert!(encode_layout_frame(&frame, 42, 6).is_err());
    }

    #[test]
    fn layout_frame_q16_round_trips_within_one_step() {
        let xyz: Vec<f32> = (0..300).map(|i| ((i * 37) % 101) as f32 * 3.7 - 150.0).collect();
        let frame = graph_compute::proto::PositionDelta {
            frame: 1,
            positions: xyz.iter().flat_map(|v| v.to_le_bytes()).collect(),
            n_nodes: 100,
            graph_revision: 3,
            selection_generation: 5,
        };
        let bytes = encode_layout_frame(&frame, 3, 5).expect("matching session");
        let f = |o: usize| f32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let (min, step) = ([f(32), f(36), f(40)], [f(44), f(48), f(52)]);
        for (i, want) in xyz.iter().enumerate() {
            let o = 56 + i * 2;
            let q = u16::from_le_bytes([bytes[o], bytes[o + 1]]);
            let got = min[i % 3] + f32::from(q) * step[i % 3];
            assert!((got - want).abs() <= step[i % 3] * 0.5 + 1e-3, "component {i}: {got} vs {want}");
        }
    }

    #[test]
    fn layout_stream_requires_current_graph_and_selection_tokens() {
        let current = LayoutStreamQuery {
            graph_revision: 42,
            selection_generation: 7,
        };
        assert!(validate_layout_stream_session(&current, 42, 7).is_ok());

        let stale_graph = LayoutStreamQuery {
            graph_revision: 41,
            selection_generation: 7,
        };
        assert!(validate_layout_stream_session(&stale_graph, 42, 7)
            .unwrap_err()
            .contains("stale graph revision"));

        let stale_selection = LayoutStreamQuery {
            graph_revision: 42,
            selection_generation: 6,
        };
        assert!(validate_layout_stream_session(&stale_selection, 42, 7)
            .unwrap_err()
            .contains("stale selection generation"));
    }

    #[test]
    fn client_log_truncates_oversize_messages_on_char_boundaries() {
        let entry = ClientLogEntry {
            level: None,
            message: "x".repeat(10_000),
            context: None,
        };
        let v = validate_client_log(entry);
        assert!(v.message.len() <= CLIENT_LOG_MAX_MESSAGE + 16);
        assert!(v.message.ends_with("…[truncated]"));

        // Multi-byte content must not split a char (String::truncate would
        // panic here).
        let entry = ClientLogEntry {
            level: Some("panic".into()),
            message: "é".repeat(10_000),
            context: Some(serde_json::json!({"panel": "gpu"})),
        };
        let v = validate_client_log(entry);
        assert!(v.message.ends_with("…[truncated]"));

        let short = ClientLogEntry {
            level: None,
            message: "fine".into(),
            context: None,
        };
        assert_eq!(validate_client_log(short).message, "fine");
    }

    #[test]
    fn initial_placement_requires_exact_finite_xyz_payload() {
        let valid: Vec<u8> = [0.0_f32, 1.0, -2.0, 3.0, 4.0, 5.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert!(validate_initial_positions(&valid, 2).is_ok());
        assert!(validate_initial_positions(&valid[..20], 2)
            .unwrap_err()
            .contains("byte length"));

        let mut nonfinite = valid;
        nonfinite[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(validate_initial_positions(&nonfinite, 2)
            .unwrap_err()
            .contains("not finite"));
    }

    // --- Static asset serving (the `router_with_host` frontend fallback) ---
    //
    // These drive `static_assets_router` — the exact service wired as the
    // router's fallback — over a throwaway dist dir, so each asserts an
    // observable transport contract a regression would break.
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt as _;

    /// A unique empty dist dir under the system temp root. Unique per call so
    /// parallel tests never collide on the same files.
    fn temp_dist(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "graph-api-assets-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn root_serves_index_html_with_revalidation_cache_control() {
        let dist = temp_dist("index");
        std::fs::write(dist.join("index.html"), b"<!doctype html><title>jc</title>").unwrap();

        let resp = static_assets_router(dist.clone())
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        // Stable-named bundles (filehash = false) must revalidate, not cache
        // immutably — see `static_assets_router`.
        assert!(resp
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("no-cache"));
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn precompressed_br_sent_only_when_accept_encoding_allows_it() {
        let dist = temp_dist("br");
        std::fs::write(dist.join("a.wasm"), b"identity-bytes").unwrap();
        std::fs::write(dist.join("a.wasm.br"), b"brotli-sibling-bytes").unwrap();

        // `accept-encoding: br` -> the `.br` sibling, verbatim, tagged `br`.
        let resp = static_assets_router(dist.clone())
            .oneshot(
                Request::builder()
                    .uri("/a.wasm")
                    .header(header::ACCEPT_ENCODING, "br")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .unwrap()
                .to_str()
                .unwrap(),
            "br"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"brotli-sibling-bytes");

        // No `accept-encoding` -> the identity file, no `Content-Encoding`.
        let resp = static_assets_router(dist.clone())
            .oneshot(
                Request::builder()
                    .uri("/a.wasm")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"identity-bytes");
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn asset_responses_vary_on_accept_encoding() {
        let dist = temp_dist("vary");
        std::fs::write(dist.join("a.wasm"), b"identity-bytes").unwrap();

        let resp = static_assets_router(dist.clone())
            .oneshot(
                Request::builder()
                    .uri("/a.wasm")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp
            .headers()
            .get(header::VARY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("accept-encoding"));
        let _ = std::fs::remove_dir_all(&dist);
    }

    // --- Asset revalidation: content-hash ETags over epoch-mtime dists ---
    //
    // Dist files come from the Nix store with epoch mtimes, so a date
    // validator is meaningless and an epoch `If-Modified-Since` must never
    // produce a 304 (that is how an upgraded server keeps users on the OLD
    // wasm forever). Revalidation is instead keyed on a content-hash ETag.

    /// Write `name` with `bytes` and force the Nix-store epoch mtime
    /// (1970-01-01T00:00:01Z).
    fn write_epoch_file(dir: &std::path::Path, name: &str, bytes: &[u8]) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
    }

    fn sha256_etag(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("\"{:x}\"", Sha256::digest(bytes))
    }

    async fn get(
        router: &axum::Router,
        uri: &str,
        headers: &[(axum::http::HeaderName, &str)],
    ) -> axum::response::Response {
        let mut req = Request::builder().uri(uri);
        for (name, value) in headers {
            req = req.header(name, *value);
        }
        router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn epoch_mtime_dist_never_304s_on_if_modified_since() {
        let dist = temp_dist("etag-ims");
        write_epoch_file(&dist, "a.wasm", b"identity-bytes");

        // Exactly what a browser revalidating against a Nix-store dist sends:
        // the epoch Last-Modified it was served before the upgrade.
        let resp = get(
            &static_assets_router(dist.clone()),
            "/a.wasm",
            &[(header::IF_MODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:01 GMT")],
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "an epoch If-Modified-Since must never yield a 304 (stale wasm forever)"
        );
        assert!(
            resp.headers().get(header::LAST_MODIFIED).is_none(),
            "dist assets must not advertise Last-Modified from an epoch mtime"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"identity-bytes");
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn etag_is_content_hash_and_if_none_match_yields_304() {
        let dist = temp_dist("etag-inm");
        write_epoch_file(&dist, "a.wasm", b"v1-bytes");
        let router = static_assets_router(dist.clone());

        let resp = get(&router, "/a.wasm", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .expect("an asset 200 must carry an ETag")
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(etag, sha256_etag(b"v1-bytes"), "ETag must be the content hash");

        let resp = get(&router, "/a.wasm", &[(header::IF_NONE_MATCH, &etag)]).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            etag
        );
        assert!(to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn upgraded_dist_serves_new_bytes_despite_old_etag() {
        // Two dists, same path, different bytes, both epoch mtime: the deploy
        // swap after an upgrade.
        let old = temp_dist("etag-old");
        write_epoch_file(&old, "jump-cannon-ui_bg.wasm", b"old-wasm");
        let new = temp_dist("etag-new");
        write_epoch_file(&new, "jump-cannon-ui_bg.wasm", b"new-wasm");

        let resp = get(
            &static_assets_router(old.clone()),
            "/jump-cannon-ui_bg.wasm",
            &[],
        )
        .await;
        let old_etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        let resp = get(
            &static_assets_router(new.clone()),
            "/jump-cannon-ui_bg.wasm",
            &[(header::IF_NONE_MATCH, old_etag.as_str())],
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a client holding the previous ETag must be re-sent the new bytes"
        );
        let new_etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_ne!(new_etag, old_etag);
        assert_eq!(new_etag, sha256_etag(b"new-wasm"));
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"new-wasm");
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_dir_all(&new);
    }

    #[tokio::test]
    async fn precompressed_variants_have_their_own_etags() {
        let dist = temp_dist("etag-br");
        write_epoch_file(&dist, "a.wasm", b"identity-bytes");
        write_epoch_file(&dist, "a.wasm.br", b"brotli-bytes");
        let router = static_assets_router(dist.clone());

        let resp = get(&router, "/a.wasm", &[(header::ACCEPT_ENCODING, "br")]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_ENCODING).unwrap(), "br");
        let br_etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(br_etag, sha256_etag(b"brotli-bytes"));
        assert_eq!(
            to_bytes(resp.into_body(), usize::MAX).await.unwrap().as_ref(),
            b"brotli-bytes"
        );

        // That tag on the identity representation must NOT 304: other bytes.
        let resp = get(&router, "/a.wasm", &[(header::IF_NONE_MATCH, br_etag.as_str())]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_ne!(
            resp.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            br_etag
        );

        // ... but revalidating the br representation with its own tag is a 304.
        let resp = get(
            &router,
            "/a.wasm",
            &[
                (header::ACCEPT_ENCODING, "br"),
                (header::IF_NONE_MATCH, br_etag.as_str()),
            ],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn root_index_has_content_etag() {
        let dist = temp_dist("etag-index");
        write_epoch_file(&dist, "index.html", b"<!doctype html><title>jc</title>");
        let router = static_assets_router(dist.clone());

        let resp = get(&router, "/", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(etag, sha256_etag(b"<!doctype html><title>jc</title>"));

        let resp = get(&router, "/", &[(header::IF_NONE_MATCH, etag.as_str())]).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        let _ = std::fs::remove_dir_all(&dist);
    }

    // --- Boot shell (`GET /`, cookie-driven) ---
    //
    // These drive `boot_shell_route` — the exact route wired at `/` — over a
    // throwaway dist whose index.html carries the boot-frame markers, so each
    // pins an observable contract of the server-rendered shell.

    /// Minimal index.html with the boot-frame markers and one static default
    /// frame between them, mirroring app/ui/index.html's structure.
    const SHELL_INDEX: &str = concat!(
        "<!doctype html><html><body>",
        "<div id=\"main\"></div>",
        "<section class=\"panel-kit-boot\" data-panel-kit-static-boot>",
        "<main class=\"panel-kit-boot-panels\">",
        "<!--panel-kit-boot-frames-->",
        "<div class=\"panel-kit-boot-panel\">",
        "<span class=\"panel-kit-boot-title-sm\">Graph</span></div>",
        "<!--/panel-kit-boot-frames-->",
        "</main></section></body></html>",
    );

    fn shell_dist(tag: &str) -> std::path::PathBuf {
        let dist = temp_dist(tag);
        std::fs::write(dist.join("index.html"), SHELL_INDEX).unwrap();
        dist
    }

    /// Drive `GET /` through the real route. `cookie` is the DECODED grammar;
    /// it is percent-encoded here exactly as the app-side writer does.
    async fn shell_get(
        dist: &std::path::Path,
        cookie: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = Request::builder().uri("/");
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, format!("jc_shell={}", urlencoding::encode(c)));
        }
        let resp = Router::new()
            .route("/", boot_shell_route(dist.to_path_buf()))
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, body)
    }

    #[tokio::test]
    async fn valid_cookie_renders_visitor_panel_rects() {
        let dist = shell_dist("shell-valid");
        let (status, headers, body) =
            shell_get(&dist, Some("v1;f;Graph,12,44,640,620;Nodes,660,44,608,620")).await;
        assert_eq!(status, StatusCode::OK);
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains(">Graph<"), "missing Graph title: {html}");
        assert!(html.contains(">Nodes<"), "missing Nodes title: {html}");
        assert!(html.contains("left:12px"), "missing first rect: {html}");
        assert!(html.contains("left:660px"), "missing second rect: {html}");
        assert!(html.contains("panel-kit-boot-panel-fixed"));
        assert!(headers
            .get(header::VARY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("cookie"));
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn absent_cookie_serves_index_byte_for_byte() {
        let dist = shell_dist("shell-none");
        let on_disk = std::fs::read(dist.join("index.html")).unwrap();
        let (status, _headers, body) = shell_get(&dist, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, on_disk);
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn every_rejection_class_falls_back_to_static_shell() {
        let dist = shell_dist("shell-reject");
        let on_disk = std::fs::read(dist.join("index.html")).unwrap();

        // 17 valid panels exceed the 16-panel cap.
        let too_many = format!(
            "v1;f;{}",
            std::iter::repeat("Graph,1,1,1,1")
                .take(17)
                .collect::<Vec<_>>()
                .join(";")
        );
        // > 1024 decoded bytes.
        let oversized = format!("v1;f;{}", "Graph,0,0,0,0;".repeat(90));
        assert!(oversized.len() > SHELL_COOKIE_MAX_BYTES);

        let cases = [
            "v2;f;Graph,12,44,640,620", // wrong version tag
            oversized.as_str(),         // oversized value
            too_many.as_str(),          // > 16 panels
            "v1;f;Graph,20001,0,0,0",   // coordinate > 20000
            "v1;f;Graph,12.5,0,0,0",    // non-integer coordinate
            "v1;f;Gr@ph,0,0,0,0",       // disallowed title character
            "v1;t;Graph,12,44,640,620", // tiling mode (viewport-derived)
        ];
        for c in cases {
            let (status, _h, body) = shell_get(&dist, Some(c)).await;
            assert_eq!(status, StatusCode::OK, "case: {c}");
            assert_eq!(body, on_disk, "should fall back unchanged: {c}");
        }
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn missing_index_is_404() {
        let dist = temp_dist("shell-missing");
        let (status, _h, _b) = shell_get(&dist, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dist);
    }

    #[test]
    fn shell_escaper_neutralizes_html_metacharacters() {
        // A title with HTML metacharacters is impossible under the cookie
        // charset, so the escaper — the trusted rendering boundary — is
        // asserted directly instead of through a (rejected) cookie.
        assert_eq!(
            shell_html_escape("<img src=x onerror=alert(1)>&\"'"),
            "&lt;img src=x onerror=alert(1)&gt;&amp;&quot;&#39;"
        );
    }
}
