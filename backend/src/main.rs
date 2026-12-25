mod worker;

use anyhow::Result;
use apalis_redis::RedisStorage;
use mithic_server::config::AppConfig;
use mithic_server::db;
use mithic_server::{AppState, routes};
use tracing::info;

// mimalloc をグローバルアロケータに設定
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = AppConfig::from_env()?;

    info!(
        "Connecting to PostgreSQL (pool max {})",
        config.database_pool_max
    );
    let db = db::create_pool(&config.database_url, config.database_pool_max).await?;

    info!("Connecting to Redis at {}", config.redis_url);
    let redis_client = db::create_redis_client(&config.redis_url).await?;
    let apalis_conn = apalis_redis::connect(config.redis_url.clone()).await?;
    let queue_storage = RedisStorage::new(apalis_conn);

    let state = AppState::new(db, redis_client, queue_storage.clone(), config.clone())?;

    // 連合配送ワーカーを同一プロセスで並走
    let federation_service = state.federation_service().clone();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let mut worker_handle = tokio::spawn(async move {
        if let Err(e) =
            worker::run_delivery_worker(queue_storage, federation_service, shutdown).await
        {
            tracing::error!("Delivery worker exited with error: {e:#}");
        }
    });

    let app = routes::create_router(state);

    let addr = format!("0.0.0.0:{}", config.server_port);
    info!("Starting server on {}", addr);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    // ConnectInfo を有効化 (レート制限のクライアント IP 用)
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    // HTTP 終了後に配送ワーカーを止める
    let _ = stop.send(());
    match tokio::time::timeout(std::time::Duration::from_secs(40), &mut worker_handle).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::warn!("Delivery worker drain timed out");
            worker_handle.abort();
            let _ = worker_handle.await;
        }
    }

    info!("Server shut down gracefully");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received");
}
