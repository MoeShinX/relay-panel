mod api;
mod cli;
mod config;
mod db;
mod dto;
mod service;

use axum::Router;
use config::Config;
use db::init::{init_db, init_pg, is_postgres_url};
use db::pg_repo::PgRepository;
use db::repo::Repository;
use db::sqlite_repo::SqliteRepository;
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let config = Config::load();

    // v1.2.5: CLI subcommands run against the same database and then exit —
    // they never start the HTTP server. Checked before anything else binds a
    // port, so a recovery command works on a host where the panel is already
    // running.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = args.first() {
        match cmd.as_str() {
            "reset-admin-password" => {
                let db = open_database(&config).await;
                let username = args.get(1).map(String::as_str).unwrap_or("admin");
                std::process::exit(cli::reset_admin_password(db, username).await);
            }
            "--help" | "-h" | "help" => {
                print!("{}", cli::USAGE);
                std::process::exit(0);
            }
            other => {
                eprintln!("未知命令：{other}\n");
                print!("{}", cli::USAGE);
                std::process::exit(2);
            }
        }
    }

    let db = open_database(&config).await;

    // v0.4.10 PR3: seed the app_settings row from REGISTRATION_ENABLED on the
    // very first boot. insert_settings_if_absent is a no-op once the row
    // exists, so the env var can NEVER re-enable registration after an admin
    // turns it off — only the admin PUT endpoint mutates the row afterwards.
    // This runs through the Repository trait so SQLite + PG share one path.
    db.insert_settings_if_absent(config.registration_enabled, 1, &[1])
        .await
        .expect("Failed to seed app settings");

    // Build the SPA fallback: ServeDir handles static assets, and any unknown
    // path falls back to index.html so client-side routing works.
    let public_dir = ServeDir::new(&config.public_dir)
        .fallback(ServeFile::new(format!("{}/index.html", config.public_dir)));

    // v0.3.9: CORS is opt-in via CORS_ORIGINS. The standard deployment is
    // same-origin (panel serves the built frontend itself), which needs NO
    // CORS layer at all. Only when the frontend runs cross-origin (Vite dev
    // server on :5173, or a split frontend/backend deploy) does the operator
    // set CORS_ORIGINS=http://localhost:5173,... and we add a restrictive
    // layer limited to exactly those origins. This replaces the old
    // `CorsLayer::permissive()`, which let ANY origin call the admin API.
    let mut app = Router::new()
        .nest("/api/v1", api::routes())
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .fallback_service(public_dir);
    if !config.cors_origins.is_empty() {
        // v1.2.12: tower-http panics on a wildcard in an origin LIST, so
        // CORS_ORIGINS=* used to crash the panel with a bare panic message.
        // Wildcard CORS is not supported on purpose (it would let any site
        // call the admin API); say so plainly instead.
        if config.cors_origins.iter().any(|o| o == "*") {
            eprintln!(
                "FATAL: CORS_ORIGINS=* is not supported — list the exact origins \
                 that may call the API, e.g. CORS_ORIGINS=https://panel.example.com\n  \
                 (leave it unset for the normal same-origin deployment)."
            );
            std::process::exit(1);
        }
        let origins: Vec<axum::http::HeaderValue> = config
            .cors_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        tracing::info!(
            "CORS enabled for origins: {} (same-origin requests are unaffected)",
            config.cors_origins.join(", ")
        );
        app = app.layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(origins))
                .allow_headers(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any),
        );
    } else {
        tracing::info!(
            "CORS disabled (same-origin deployment). Set CORS_ORIGINS for cross-origin dev/split deploy."
        );
    }
    // Security response headers (CSP, X-Frame-Options, X-Content-Type-Options,
    // Referrer-Policy, Permissions-Policy) on every response — API + static SPA
    // assets. HSTS is intentionally NOT set here (it belongs to the HTTPS/proxy
    // layer; the panel may listen on plain HTTP behind Caddy). See
    // api::security_headers for the exact policy.
    let app = api::security_headers::apply_security_headers(app);
    let state = api::AppState {
        db,
        config: config.clone(),
        release_cache: api::system::ReleaseCache::new(),
        node_connections: api::ws::NodeConnections::new(),
        diagnose: api::diagnose::DiagnoseRegistry::new(),
        geoip_in_flight: std::sync::Arc::new(tokio::sync::Mutex::new(
            std::collections::HashSet::new(),
        )),
    };

    // v1.2.0: scheduled rule restarts. Shares the AppState (and therefore the
    // same node WS registry) with the HTTP handlers, so a scheduled restart goes
    // out over exactly the same control channel as a manual one.
    service::auto_restart::spawn(state.clone());

    // v1.2.0: node offline/recovery alerting. Runs unconditionally — it tracks
    // state even when notifications are disabled, so turning them on later
    // doesn't immediately fire for outages that started before.
    service::node_watch::spawn(state.clone());

    // v1.2.0: traffic-history retention. The history table has no FK, so this
    // sweeper is the only thing that ever deletes its rows.
    service::history_prune::spawn(state.clone());

    let app = app.with_state(state);

    let addr: SocketAddr = config.listen.parse().expect("Invalid listen address");
    tracing::info!(
        "RelayPanel listening on {} (public dir: {})",
        addr,
        config.public_dir
    );

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    // v1.2.12: connect info gives login/register the TCP peer for their
    // per-IP attempt limit (api::auth_throttle).
    //
    // v1.3.8: stop cleanly on SIGTERM / Ctrl+C. In the container the panel is
    // PID 1, where a signal without a handler is simply ignored, so `docker
    // stop` used to wait out its 10 s and then SIGKILL mid-request. Now the
    // listener closes, in-flight requests get up to SHUTDOWN_GRACE to finish,
    // and the process exits (node WebSockets are dropped; nodes reconnect).
    let stop = Arc::new(tokio::sync::Notify::new());
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let stop = stop.clone();
        async move { stop.notified().await }
    })
    .into_future();
    tokio::pin!(server);
    tokio::select! {
        r = &mut server => r.unwrap(),
        () = shutdown_signal() => {
            tracing::info!(
                "shutdown signal received; finishing in-flight requests (up to {}s)",
                SHUTDOWN_GRACE.as_secs()
            );
            stop.notify_one();
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut server).await {
                Ok(r) => r.unwrap(),
                Err(_) => tracing::warn!("requests still running after the grace period; exiting"),
            }
        }
    }
    tracing::info!("RelayPanel stopped");
}

/// v1.3.8: how long a shutdown waits for in-flight requests. Below Docker's
/// default 10 s stop timeout so the panel exits on its own before SIGKILL.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

/// Resolves on SIGTERM (docker stop, systemd), Ctrl+C, or Ctrl+Break on Windows.
async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    // Windows has no SIGTERM; Ctrl+Break is the closest console equivalent.
    #[cfg(windows)]
    let term = async {
        match tokio::signal::windows::ctrl_break() {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(any(unix, windows)))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = term => {}
    }
}

/// Open the configured backend, run migrations, and return the repository.
/// Shared by the server path and the CLI subcommands so they can never
/// diverge on which database they touch.
async fn open_database(config: &Config) -> Arc<dyn Repository> {
    // v0.4.3: backend is chosen at startup by the database_url prefix and is
    // fixed for the process lifetime — NO runtime switching, NO fallback. If
    // the URL is a PostgreSQL DSN, we init PG; anything else (including the
    // default SQLite file path) inits SQLite.
    //
    // Fail-fast contract: a configured PG backend that can't connect MUST
    // terminate startup. Falling back to SQLite would silently write data
    // locally while the user believes it's in PG — strictly worse than a crash.
    // The `?` in init_db/init_pg propagates errors to `.expect()`, which panics
    // and exits with a non-zero status. No `unwrap_or_else(fallback)` branch.
    if is_postgres_url(&config.database_path) {
        tracing::info!("database backend: PostgreSQL");
        let pool = init_pg(&config.database_path)
            .await
            .expect("Failed to initialize PostgreSQL database");
        Arc::new(PgRepository::new(pool))
    } else {
        if config.database_path == "sqlite::memory:" || config.database_path.is_empty() {
            tracing::info!("database backend: SQLite (in-memory / default)");
        } else {
            tracing::info!("database backend: SQLite ({})", config.database_path);
        }
        let pool = init_db(&config.database_path)
            .await
            .expect("Failed to initialize SQLite database");
        Arc::new(SqliteRepository::new(pool))
    }
}
