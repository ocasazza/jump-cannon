use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use data_loader::{HostedImporter, Importer};
use graph_api::{
    compute_broker::{ComputeBroker, RemoteLayout},
    gpu_session::{GpuSessionConfig, GpuSessionHandle},
    importer_catalog::ImporterCatalog,
    progress::ProgressLog,
    router_with_host,
    source_host::SwitchConfig,
    vault_loader, AppState,
};

/// Resolution order: CLI flag > env var (VAULT_ROOT) > .env file > current directory.
#[derive(Parser)]
#[command(name = "graph-api")]
struct Args {
    /// Vault root directory. Falls back to $VAULT_ROOT, then .env, then $PWD.
    #[arg(short, long, env = "VAULT_ROOT")]
    vault_root: Option<PathBuf>,
    /// Listen port (0 = OS picks). Override with $GRAPH_API_PORT.
    #[arg(short, long, env = "GRAPH_API_PORT", default_value_t = 0)]
    port: u16,
    /// Listen host. Defaults to 127.0.0.1; set 0.0.0.0 (or [::]) for
    /// container bind. `$GRAPH_API_HOST` is the matching env var.
    #[arg(long, env = "GRAPH_API_HOST", default_value = "127.0.0.1")]
    host: String,
    /// Don't auto-open the browser. Override with $GRAPH_API_NO_BROWSER=true.
    #[arg(long, env = "GRAPH_API_NO_BROWSER")]
    no_browser: bool,
    /// Serve /assets and / from this directory at request time (the
    /// frontend dist, e.g. app/ui/dist). Without it, assets 404.
    #[arg(long, env = "JUMP_CANNON_ASSETS_DIR")]
    assets_dir: Option<PathBuf>,
    /// URL of the graph-compute gRPC worker. When unset or empty, the compute
    /// broker is disabled.
    #[arg(long, env = "JUMP_CANNON_COMPUTE_URL")]
    compute_url: Option<String>,
    /// Disable the filesystem watcher. Useful for one-shot CLI usage; the
    /// docker container leaves this unset so live reload works.
    #[arg(long, env = "GRAPH_API_NO_WATCH")]
    no_watch: bool,
    /// Periodic full-rescan fallback for filesystem importers, in seconds.
    /// This catches writes whose filesystem notifications do not propagate
    /// across another pod or mount. Set to 0 to disable the fallback.
    #[arg(
        long,
        env = "JUMP_CANNON_FILESYSTEM_RESCAN_SECONDS",
        default_value_t = 0
    )]
    filesystem_rescan_seconds: u64,
    /// Data source: obsidian (default), kubernetes, okf, pest, github,
    /// httpjson, or native (in-process water-sheet generator). Package-driven
    /// kinds (pest, httpjson, tvix) take their
    /// behaviour from a package, so a new API — or a new graph generator — is a
    /// package, not a new source kind. Graph generators are `engine = "tvix"`
    /// packages selected through the importer catalog, not `--source`.
    /// Runtime Pest packages are trusted administrator-installed code; the
    /// unauthenticated HTTP API does not accept grammar uploads.
    #[arg(long, env = "JUMP_CANNON_SOURCE", default_value = "obsidian")]
    source: String,
    /// Bounded JSON catalog of deployment-owned importer source instances.
    /// It is exposed read-only at GET /importers. Without
    /// --importer-switch-group, switching to another source still requires a
    /// Helm rollout; with it, runnable sources become per-viewer selectable.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_CATALOG_JSON")]
    importer_catalog_json: Option<String>,
    /// NetBird group allowed to view non-default importer sources at runtime.
    /// Unset disables runtime switching entirely: the x-jump-cannon-source
    /// header is ignored and every request serves the deployment default.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_SWITCH_GROUP")]
    importer_switch_group: Option<String>,
    /// Header carrying the caller's comma-separated group memberships,
    /// injected by the authenticating proxy.
    #[arg(
        long,
        env = "JUMP_CANNON_USER_GROUPS_HEADER",
        default_value = "x-netbird-groups"
    )]
    user_groups_header: String,
    /// JSON source-instance configuration used by --source=kubernetes.
    /// Credentials are resolved by kube-rs from kubeconfig or the pod's
    /// explicitly mounted service-account projection, never from this file.
    #[arg(long, env = "JUMP_CANNON_KUBERNETES_CONFIG")]
    kubernetes_config: Option<PathBuf>,
    /// Stable ASCII slug used to namespace OKF node IDs.
    #[arg(long, env = "JUMP_CANNON_OKF_SOURCE_ID", default_value = "default")]
    okf_source_id: String,
    /// Number of disconnected 3-node water molecules for --source=native.
    /// Bound from JUMP_CANNON_NATIVE_MOLECULES in the chart.
    #[arg(long, env = "JUMP_CANNON_NATIVE_MOLECULES", default_value_t = 20_000)]
    native_molecules: u64,
    /// Sheet lattice rows for --source=native.
    #[arg(long, env = "JUMP_CANNON_NATIVE_ROWS", default_value_t = 256)]
    native_rows: u64,
    /// Sheet lattice columns for --source=native.
    #[arg(long, env = "JUMP_CANNON_NATIVE_COLS", default_value_t = 256)]
    native_cols: u64,
    /// Stable ASCII slug used to namespace native node IDs
    /// (`native:{source_id}:w0_O`, …). Bound from JUMP_CANNON_NATIVE_SOURCE_ID.
    #[arg(long, env = "JUMP_CANNON_NATIVE_SOURCE_ID", default_value = "default")]
    native_source_id: String,
    /// GitHub repository slug (`owner/repo`) backing --source=github.
    #[arg(long, env = "JUMP_CANNON_GITHUB_REPO")]
    github_repo: Option<String>,
    /// GitHub branch, tag, or commit SHA to poll.
    #[arg(long, env = "JUMP_CANNON_GITHUB_REF", default_value = "main")]
    github_ref: String,
    /// Subdirectory within the repository holding the vault corpus.
    #[arg(
        long,
        env = "JUMP_CANNON_GITHUB_PATH",
        default_value = "charts/jump-cannon/knowledge"
    )]
    github_path: String,
    /// Bearer token for private repositories. Prefer the env var so the token
    /// stays out of process argument lists; it is never logged.
    #[arg(long, env = "JUMP_CANNON_GITHUB_TOKEN")]
    github_token: Option<String>,
    /// Codeload poll cadence in milliseconds (ETag-revalidated). 0 disables
    /// polling and advertises a static one-shot snapshot.
    #[arg(
        long,
        env = "JUMP_CANNON_GITHUB_POLL_INTERVAL_MS",
        default_value_t = 60000
    )]
    github_poll_interval_ms: u64,
    /// Root of the tarball extraction cache. Defaults to a per-host tempdir.
    #[arg(long, env = "JUMP_CANNON_GITHUB_CACHE_DIR")]
    github_cache_dir: Option<PathBuf>,
    /// Stable ASCII slug used to namespace GitHub node IDs. Defaults to the
    /// sanitized repository slug (e.g. "ocasazza-jump-cannon").
    #[arg(long, env = "JUMP_CANNON_GITHUB_SOURCE_ID")]
    github_source_id: Option<String>,
    /// Root of the JSON API bound to an `httpjson` package, e.g.
    /// http://hindsight-api-proxy.hindsight.svc.cluster.local. Required by
    /// --source=httpjson.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_ENDPOINT")]
    importer_endpoint: Option<String>,
    /// Value for one variable the package declares, as `name=value`
    /// (repeatable). The package names its variables; the deployment supplies
    /// them, e.g. `--importer-var bank=omp`.
    #[arg(long = "importer-var", env = "JUMP_CANNON_IMPORTER_VARS", value_delimiter = ',')]
    importer_vars: Vec<String>,
    /// Bearer token for an authenticated API. Prefer the env var so the token
    /// stays out of process argument lists; it is never logged.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_TOKEN")]
    importer_token: Option<String>,
    /// Stable ASCII slug namespacing this instance's node IDs. Defaults to the
    /// package's sanitized metadata id.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_SOURCE_ID")]
    importer_source_id: Option<String>,
    /// Poll cadence in milliseconds for package-driven remote sources. 0
    /// advertises a static one-shot snapshot.
    #[arg(
        long,
        env = "JUMP_CANNON_IMPORTER_POLL_INTERVAL_MS",
        default_value_t = 60000
    )]
    importer_poll_interval_ms: u64,
    /// Directory the chart mounts every httpjson catalog package into
    /// (shared by the rollout `--importer-manifest` binding and every
    /// catalog-declared httpjson alternate). Required for the latter; the
    /// rollout path still resolves its own full path via `--importer-manifest`.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_PACKAGES_DIR")]
    importer_packages_dir: Option<PathBuf>,
    /// Writable directory for runtime-side overlay files
    /// (`catalog.local.json`, `variables.local.json`). Defaults to
    /// `--importer-packages-dir` when unset. Set this when the packages
    /// directory is a read-only ConfigMap and overlays need an emptyDir.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_OVERLAY_DIR")]
    importer_overlay_dir: Option<PathBuf>,
    /// Root directory for the httpjson response-body byte cache. When
    /// set, every httpjson source caches fetched pages here, keyed by URL.
    /// Survives process restarts; TTL is driven by the source's poll interval.
    /// Expired pages from a previous run serve the first import; one
    /// background re-import then refreshes them.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_CACHE_DIR")]
    importer_cache_dir: Option<PathBuf>,
    /// Versioned TOML importer package. Required by --source=pest (a Pest
    /// grammar + capture map) and --source=httpjson (endpoints + mapping).
    #[arg(long, env = "JUMP_CANNON_IMPORTER_MANIFEST")]
    importer_manifest: Option<PathBuf>,
    /// Filesystem input bound to --importer-manifest. Required by --source=pest.
    #[arg(long, env = "JUMP_CANNON_IMPORTER_INPUT")]
    importer_input: Option<PathBuf>,
    /// Path to the chart-rendered compute Job session template (YAML or JSON,
    /// mounted from a ConfigMap). When set (and a kube client is available),
    /// the on-demand GPU session controller runs; unset = the feature is fully
    /// disabled and /compute/session reports {"enabled": false}.
    #[arg(long, env = "JUMP_CANNON_GPU_SESSION_TEMPLATE")]
    gpu_session_template: Option<PathBuf>,
    /// Stable name of the session Job and its Service (the chart passes its
    /// fullname so Rust never duplicates Helm naming logic). Required with
    /// --gpu-session-template.
    #[arg(long, env = "JUMP_CANNON_GPU_SESSION_CLUSTER_NAME")]
    gpu_session_cluster_name: Option<String>,
    /// Namespace holding the session Job, Service, and Kueue Workloads.
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_NAMESPACE",
        default_value = "gpu-workloads"
    )]
    gpu_session_namespace: String,
    /// graph-compute gRPC port the session Service exposes (the chart passes
    /// graphCompute.service.port).
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_COMPUTE_PORT",
        default_value_t = 50051
    )]
    gpu_session_compute_port: u16,
    /// Idle auto-park timeout in seconds (no layout subscribers).
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_IDLE_SECONDS",
        default_value_t = 900
    )]
    gpu_session_idle_seconds: u64,
    /// Kueue admission timeout in seconds before the session fails.
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_ADMISSION_TIMEOUT",
        default_value_t = 600
    )]
    gpu_session_admission_timeout_seconds: u64,
    /// Controller-side hard session cap in seconds (ready → parking). Also
    /// stamped as the Kueue max-exec-time label default.
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_MAX_SECONDS",
        default_value_t = 14400
    )]
    gpu_session_max_seconds: u64,
    /// Start timeout in seconds (admitted → ready) before the session fails.
    #[arg(
        long,
        env = "JUMP_CANNON_GPU_SESSION_START_TIMEOUT",
        default_value_t = 900
    )]
    gpu_session_start_timeout_seconds: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let vault_root = args
        .vault_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap());

    // Retired source kinds. `generate` and `tvix` are no longer compiled source
    // kinds carrying data: graph generators are `engine = "tvix"` importer
    // packages that bind their Nix expression's runtime parameters (node count,
    // seed, cluster count, …) at apply time, exactly as httpjson binds its
    // variables. Point the operator at the packages and the catalog binding
    // rather than falling through to the generic unknown-source error.
    if matches!(
        args.source.to_lowercase().as_str(),
        "generate" | "gen" | "random" | "tvix" | "nix"
    ) {
        anyhow::bail!(
            "--source={} is retired: graph generators are now `engine = \"tvix\"` packages. \
             Bind charts/jump-cannon/packages/generate-random.toml or generate-clusters.toml \
             as a catalog source of kind `tvix` (with `tvix.package` and per-parameter values) \
             and select it through the importer catalog.",
            args.source
        );
    }

    // Select the data loader.
    let source_kind = data_loader::SourceKind::parse(&args.source).with_context(|| {
        format!(
            "unknown source {:?}; expected one of {}",
            args.source,
            data_loader::SourceKind::all().join(", ")
        )
    })?;

    // Runtime per-viewer source switching. Fail-closed: an unset (or blank)
    // group disables the feature and the selection header is ignored.
    let switch = SwitchConfig::new(args.importer_switch_group.clone(), &args.user_groups_header);
    if switch.enabled() {
        tracing::info!(
            group = args.importer_switch_group.as_deref().unwrap_or_default(),
            groups_header = %args.user_groups_header,
            "runtime importer switching enabled"
        );
    }

    let mut importer_catalog = ImporterCatalog::parse_with_runtime_switch(
        args.importer_catalog_json.as_deref(),
        source_kind.clone(),
        switch.enabled(),
    )
    .map_err(anyhow::Error::msg)
    .context("invalid deployment importer catalog")?;
    // Runtime-authored sources (`POST /importers`) persist in the packages
    // dir; a broken overlay must not take the deployment down with it.
    // Overlay files (`catalog.local.json`, `variables.local.json`) persist
    // in `importer_overlay_dir` when set, or fall back to `importer_packages_dir`.
    let overlay_load_dir = args.importer_overlay_dir.as_ref().or(args.importer_packages_dir.as_ref());
    if let Some(dir) = overlay_load_dir {
        match importer_catalog.load_overlay(dir) {
            Ok(0) => {}
            Ok(merged) => tracing::info!(merged, "merged runtime importer catalog overlay"),
            Err(error) => tracing::warn!(%error, "ignoring runtime importer catalog overlay"),
        }
    }

    // Runtime variable overrides (`PUT /importers/:id/variables`) persist
    // beside the overlay; same posture — a broken file must not take the
    // deployment down with it.
    if let Some(dir) = overlay_load_dir {
        match importer_catalog.load_variables_overlay(dir) {
            Ok(0) => {}
            Ok(applied) => tracing::info!(applied, "applied runtime importer variable overrides"),
            Err(error) => tracing::warn!(%error, "ignoring runtime importer variable overrides"),
        }
    }

    let importer: Box<dyn Importer> = match source_kind {
        data_loader::SourceKind::World => {
            anyhow::bail!(
                "`--source world` is not a standalone source: shared worlds are hosted by the session manager (crates/session-manager)"
            )
        }
        data_loader::SourceKind::Obsidian => {
            tracing::info!(vault_root = %vault_root.display(), "using obsidian loader");
            Box::new(vault_links::ObsidianLoader::new(vault_root.clone()))
        }
        data_loader::SourceKind::Kubernetes => {
            let path = args.kubernetes_config.as_ref().with_context(|| {
                "--source=kubernetes requires --kubernetes-config / JUMP_CANNON_KUBERNETES_CONFIG"
            })?;
            let raw = std::fs::read_to_string(path).with_context(|| {
                format!("failed to read Kubernetes source config {}", path.display())
            })?;
            let config: kubernetes_importer::KubernetesSourceConfig = serde_json::from_str(&raw)
                .with_context(|| format!("invalid Kubernetes source config {}", path.display()))?;
            tracing::info!(
                source_id = %config.source_id,
                resources = config.resources.len(),
                "using Kubernetes importer"
            );
            Box::new(kubernetes_importer::build_importer(config)?)
        }
        data_loader::SourceKind::Okf => {
            tracing::info!(
                source_id = %args.okf_source_id,
                root = %vault_root.display(),
                "using Open Knowledge Format importer"
            );
            Box::new(okf_importer::OkfImporter::new(
                vault_root.clone(),
                args.okf_source_id.clone(),
            )?)
        }
        data_loader::SourceKind::Pest => {
            let manifest_path = args.importer_manifest.as_ref().with_context(|| {
                "--source=pest requires --importer-manifest / JUMP_CANNON_IMPORTER_MANIFEST"
            })?;
            let input_path = args.importer_input.as_ref().with_context(|| {
                "--source=pest requires --importer-input / JUMP_CANNON_IMPORTER_INPUT"
            })?;
            let manifest_len = std::fs::metadata(manifest_path)
                .with_context(|| {
                    format!(
                        "failed to inspect importer package {}",
                        manifest_path.display()
                    )
                })?
                .len() as usize;
            anyhow::ensure!(
                manifest_len <= importer::HARD_LIMITS.manifest_bytes,
                "importer package {} is {} bytes; hard limit is {} bytes",
                manifest_path.display(),
                manifest_len,
                importer::HARD_LIMITS.manifest_bytes
            );
            let raw = std::fs::read(manifest_path).with_context(|| {
                format!(
                    "failed to read importer package {}",
                    manifest_path.display()
                )
            })?;
            let package = importer::ValidatedPackage::from_toml_bytes(&raw)
                .with_context(|| format!("invalid importer package {}", manifest_path.display()))?;
            tracing::info!(
                importer = %package.manifest().metadata.id,
                version = %package.manifest().metadata.version,
                input = %input_path.display(),
                "using trusted runtime Pest importer"
            );
            Box::new(
                importer::FilesystemImporter::new(package, input_path.clone()).with_context(|| {
                    format!(
                        "importer package {} does not select the pest engine",
                        manifest_path.display()
                    )
                })?,
            )
        }
        data_loader::SourceKind::GitHub => {
            let repo = args.github_repo.clone().with_context(|| {
                "--source=github requires --github-repo / JUMP_CANNON_GITHUB_REPO"
            })?;
            let source_id = args
                .github_source_id
                .clone()
                .unwrap_or_else(|| github_importer::sanitize_source_id(&repo));
            let cache_dir = args
                .github_cache_dir
                .clone()
                .unwrap_or_else(|| std::env::temp_dir().join("jump-cannon-github"));
            let config = github_importer::GitHubSourceConfig {
                source_id,
                repo,
                git_ref: args.github_ref.clone(),
                path: args.github_path.clone(),
                token: args.github_token.clone(),
                poll_interval_ms: args.github_poll_interval_ms,
                cache_dir,
                max_bytes: github_importer::DEFAULT_MAX_TARBALL_BYTES,
            };
            // The token is deliberately absent from this log line.
            tracing::info!(
                source_id = %config.source_id,
                repo = %config.repo,
                git_ref = %config.git_ref,
                path = %config.path,
                poll_interval_ms = config.poll_interval_ms,
                "using GitHub importer"
            );
            Box::new(github_importer::GitHubImporter::new(config)?)
        }
        data_loader::SourceKind::Native => {
            let config = native_importer::NativeSourceConfig {
                source_id: args.native_source_id.clone(),
                molecules: args.native_molecules,
                rows: args.native_rows,
                cols: args.native_cols,
            };
            tracing::info!(
                source_id = %config.source_id,
                molecules = config.molecules,
                rows = config.rows,
                cols = config.cols,
                "using native water-sheet generator"
            );
            Box::new(native_importer::NativeImporter::new(config)?)
        }
        data_loader::SourceKind::HttpJson => {
            let manifest_path = args.importer_manifest.as_ref().with_context(|| {
                "--source=httpjson requires --importer-manifest / JUMP_CANNON_IMPORTER_MANIFEST"
            })?;
            let endpoint = args.importer_endpoint.clone().with_context(|| {
                "--source=httpjson requires --importer-endpoint / JUMP_CANNON_IMPORTER_ENDPOINT"
            })?;
            let (package, definition) =
                graph_api::importer_package::load_importer_package(manifest_path)
                    .map_err(anyhow::Error::msg)?;
            tracing::info!(
                package = %definition.path.display(),
                "loaded importer package"
            );
            let variables = parse_importer_vars(&args.importer_vars)?;
            let source_id = args
                .importer_source_id
                .clone()
                .unwrap_or_else(|| sanitize_source_id(&package.manifest().metadata.id));
            let instance = importer::InstanceConfig {
                source_id,
                base_url: endpoint,
                variables,
                token: args.importer_token.clone(),
                poll_interval_ms: args.importer_poll_interval_ms,
            };
            // The token is deliberately absent from this log line.
            tracing::info!(
                package = %package.manifest().metadata.id,
                version = %package.manifest().metadata.version,
                source_id = %instance.source_id,
                endpoint = %instance.base_url,
                variables = ?instance.variables,
                poll_interval_ms = instance.poll_interval_ms,
                "using HTTP/JSON package importer"
            );
            Box::new(importer::build_importer(package, instance, args.importer_cache_dir.clone())?)
        }
    };

    // This CLI is the trusted host configuration surface: every selectable
    // source is either compiled into graph-api (including OKF) or an explicitly
    // bound, administrator-installed native Pest package. Descriptor requests do not
    // grant themselves; the host records the exact tuples here. A future
    // untrusted upload/control-plane path must select a reviewed subset instead
    // of applying this trusted-source policy.
    let host_grants = importer.descriptor().capabilities;
    let importer = HostedImporter::new(importer, host_grants)?;

    // Shared progress log. Surfaces "Scanning vault / Computing metrics /
    // Seeding positions / Rebuilding search index" task bars to the
    // frontend footer via GET /progress.
    let progress = Arc::new(ProgressLog::new());

    // Initial graph load — emit progress events so the bootstrap fetch
    // sees a populated /progress response on the first poll.
    let loaded = match vault_loader::load_with_progress(&importer, Some(&progress)).await? {
        data_loader::ImportOutcome::Loaded(loaded) => loaded,
        // Defensive: a cold importer cannot report Unchanged on the very
        // first import. If one ever does there is no prior snapshot to
        // keep and no honest graph to install, so fail startup loudly
        // rather than serving an empty vault.
        data_loader::ImportOutcome::Unchanged => {
            return Err(anyhow::anyhow!(
                "importer {} reported the source unchanged before the first load; \
                 no snapshot exists to keep",
                importer.descriptor().id
            ));
        }
    };
    let boot_stale = importer.served_stale();

    if let Some(dir) = &args.assets_dir {
        tracing::info!(assets_dir = %dir.display(), "dev mode: serving assets from disk");
    }

    let compute_broker = ComputeBroker::new();

    // On-demand GPU session controller. Spawned only when the chart mounted
    // a session template AND a kube client is available (in-cluster SA or
    // kubeconfig); every failure path disables the feature with one log line
    // — local `just dev-up` is completely unaffected (R11).
    let gpu_session = build_gpu_session(&args, compute_broker.clone(), progress.clone()).await;

    let state = {
        let vault_root = vault_root.clone();
        let progress = progress.clone();
        let compute_broker = compute_broker.clone();
        tokio::task::spawn_blocking(move || {
            AppState::new_with_importer_catalog(
                vault_root,
                importer,
                loaded,
                args.assets_dir,
                compute_broker,
                progress,
                importer_catalog,
            )
        })
        .await
        .map_err(|error| {
            data_loader::ImportError::Map {
                message: format!("snapshot build panicked during boot: {error}"),
            }
        })?
    }?
    .with_gpu_session(gpu_session);

    if let Some(compute_url) =
        graph_api::compute_broker::configured_worker_url(args.compute_url.as_deref())
    {
        let broker = compute_broker.clone();
        // ADR-002: pick + tune the remote layout engine from env. Empty/unset
        // ⇒ the worker's startup default (backward compatible).
        let remote_layout = RemoteLayout::from_env();
        let push_state = state.clone();
        tokio::spawn(async move {
            match broker
                .connect_with(compute_url.clone(), remote_layout)
                .await
            {
                Ok(()) => {
                    tracing::info!(url = %compute_url, "connected to graph-compute worker");
                    // Hand the worker the vault graph — its boot graph is a
                    // demo placeholder; remote engines must simulate ours.
                    graph_api::server::push_graph_to_worker(&push_state).await;
                }
                Err(e) => tracing::warn!(
                    url = %compute_url,
                    "graph-compute unreachable: {e}; /graph/layout/stream will return 503"
                ),
            }
        });
    } else {
        tracing::info!(
            "compute broker disabled (--compute-url / JUMP_CANNON_COMPUTE_URL unset or empty); \
             /graph/layout/stream will return 503"
        );
    }
    if boot_stale {
        graph_api::spawn_revalidation(&state);
    }

    // Live reload follows the active importer's watch plan (filesystem,
    // polling, push, or static) rather than assuming an Obsidian directory.
    if !args.no_watch {
        let _ = graph_api::watcher::spawn(state.clone(), args.filesystem_rescan_seconds);
    } else {
        tracing::info!("filesystem watcher disabled (--no-watch)");
    }

    let app = router_with_host(graph_api::source_host::SourceHost::with_packages_and_overlay_dir_and_cache(
        state,
        switch,
        args.importer_packages_dir.clone(),
        args.importer_overlay_dir.clone(),
        args.importer_cache_dir.clone(),
    ));

    let host: std::net::IpAddr = args.host.parse().unwrap_or_else(|_| {
        tracing::warn!(host = %args.host, "invalid --host, defaulting to 127.0.0.1");
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1))
    });
    let addr = std::net::SocketAddr::new(host, args.port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let url = format!("http://{}/", bound);
    tracing::info!(%url, "listening");
    println!("{}", url);

    if !args.no_browser {
        graph_api::browser::open_url(&url);
    }

    // When bound to IPv4 loopback (the dev default), also serve on IPv6
    // loopback at the same port. Safari/WebKit resolve `localhost` to `::1`
    // first, so without this a user who opens `http://localhost:<port>` can't
    // even reach the page. Best-effort: a bind failure here (no IPv6 stack,
    // port race) is non-fatal — the IPv4 listener still serves.
    if host == std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)) {
        let v6 = std::net::SocketAddr::new(
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            bound.port(),
        );
        match tokio::net::TcpListener::bind(v6).await {
            Ok(l6) => {
                tracing::info!(url = %format!("http://{}/", v6), "also listening (IPv6 loopback)");
                let app6 = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(l6, app6).await {
                        tracing::warn!(error = %e, "IPv6 loopback server exited");
                    }
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not also bind [::1]; localhost-over-IPv6 won't reach this server")
            }
        }
    }

    axum::serve(listener, app).await?;
    Ok(())
}

/// Parse repeated `--importer-var name=value` bindings. A malformed pair is a
/// configuration error naming the offending argument, never a silent skip.
fn parse_importer_vars(
    pairs: &[String],
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let mut variables = std::collections::BTreeMap::new();
    for pair in pairs {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').with_context(|| {
            format!("--importer-var expects name=value, got {pair:?}")
        })?;
        let (name, value) = (name.trim(), value.trim());
        anyhow::ensure!(
            !name.is_empty() && !value.is_empty(),
            "--importer-var expects a non-empty name and value, got {pair:?}"
        );
        anyhow::ensure!(
            variables.insert(name.to_string(), value.to_string()).is_none(),
            "--importer-var {name:?} was supplied twice"
        );
    }
    Ok(variables)
}

/// Fold an arbitrary package id into the `[a-z0-9._-]` source-id charset.
fn sanitize_source_id(package_id: &str) -> String {
    let sanitized: String = package_id
        .to_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .take(data_loader::identity::MAX_SOURCE_ID_BYTES)
        .collect();
    if sanitized.is_empty() {
        "httpjson".to_string()
    } else {
        sanitized
    }
}

/// Build the GPU session controller from CLI/env config. Returns `None`
/// (feature disabled) when no template is configured or any boot-time
/// prerequisite fails — each branch logs exactly once and the server keeps
/// running (the session feature fails loudly, never the process).
async fn build_gpu_session(
    args: &Args,
    broker: ComputeBroker,
    progress: Arc<ProgressLog>,
) -> Option<GpuSessionHandle> {
    let Some(template_path) = &args.gpu_session_template else {
        tracing::info!(
            "gpu session controller disabled (no --gpu-session-template / \
             JUMP_CANNON_GPU_SESSION_TEMPLATE)"
        );
        return None;
    };
    let Some(cluster_name) = args.gpu_session_cluster_name.clone() else {
        tracing::error!(
            "gpu session disabled: --gpu-session-template is set but \
             --gpu-session-cluster-name / JUMP_CANNON_GPU_SESSION_CLUSTER_NAME is missing"
        );
        return None;
    };
    let template = match graph_api::gpu_session::template::SessionTemplate::load(
        template_path,
        &cluster_name,
        &args.gpu_session_namespace,
    ) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "gpu session disabled: invalid session template");
            return None;
        }
    };
    let client = match kube::Client::try_default().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "gpu session disabled: no kube client (not in cluster, no kubeconfig)");
            return None;
        }
    };
    tracing::info!(
        cluster = %cluster_name,
        namespace = %args.gpu_session_namespace,
        "gpu session controller enabled"
    );
    Some(GpuSessionHandle::spawn(
        GpuSessionConfig {
            cluster_name,
            namespace: args.gpu_session_namespace.clone(),
            compute_port: args.gpu_session_compute_port,
            template,
            idle_timeout: std::time::Duration::from_secs(args.gpu_session_idle_seconds),
            admission_timeout: std::time::Duration::from_secs(
                args.gpu_session_admission_timeout_seconds,
            ),
            max_session: std::time::Duration::from_secs(args.gpu_session_max_seconds),
            start_timeout: std::time::Duration::from_secs(
                args.gpu_session_start_timeout_seconds,
            ),
        },
        client,
        broker,
        progress,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use graph_api::compute_broker::configured_worker_url;

    #[test]
    fn empty_compute_url_flag_disables_the_broker() {
        let args = Args::try_parse_from(["graph-api", "--compute-url", ""]).expect("parses");
        assert_eq!(configured_worker_url(args.compute_url.as_deref()), None);
    }

    #[test]
    fn empty_compute_url_env_disables_the_broker() {
        // A deployment that renders the key with no value behaves like one
        // that omits it; only this test touches the variable.
        std::env::set_var("JUMP_CANNON_COMPUTE_URL", "");
        let args = Args::try_parse_from(["graph-api"]).expect("parses");
        std::env::remove_var("JUMP_CANNON_COMPUTE_URL");
        assert_eq!(configured_worker_url(args.compute_url.as_deref()), None);
    }

    #[test]
    fn configured_compute_url_enables_the_broker() {
        let args = Args::try_parse_from([
            "graph-api",
            "--compute-url",
            "http://jump-cannon-compute.gpu-workloads.svc:50051",
        ])
        .expect("parses");
        assert_eq!(
            configured_worker_url(args.compute_url.as_deref()).as_deref(),
            Some("http://jump-cannon-compute.gpu-workloads.svc:50051")
        );
    }
}
