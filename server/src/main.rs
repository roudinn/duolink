mod signal;
mod stun;
mod relay;

use std::{
    env,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use axum::serve::ListenerExt;
use tokio::net::TcpListener;

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(16)
        .enable_all()
        .build()?;
    runtime.block_on(run())
}

async fn run() -> Result<()> {
    let state_dir =
        PathBuf::from(env::var_os("DUOLINK_STATE_DIR").context("DUOLINK_STATE_DIR is required")?);
    std::fs::create_dir_all(&state_dir)?;
    let signal = signal::Signal::open(&state_dir.join("signal.db"))?;
    let http =
        TcpListener::bind(env::var("DUOLINK_HTTP").unwrap_or_else(|_| "127.0.0.1:8705".into()))
            .await?;
    let stun_a =
        stun::bind(&env::var("DUOLINK_STUN_A").context("DUOLINK_STUN_A is required")?).await?;
    let stun_b =
        stun::bind(&env::var("DUOLINK_STUN_B").context("DUOLINK_STUN_B is required")?).await?;
    eprintln!(
        "DuoLink listening on {}, STUN {} and {}",
        http.local_addr()?,
        stun_a.local_addr()?,
        stun_b.local_addr()?
    );
    let http = http.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    let cleanup = signal.clone();
    let mut cleanup_stop = shutdown_rx.clone();
    let cleanup_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(60),
            Duration::from_secs(60),
        );
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if cleanup.cleanup().await.is_err() {
                        eprintln!("signal store cleanup failed");
                    }
                }
                _ = cleanup_stop.changed() => break,
            }
        }
    });

    let mut http_stop = shutdown_rx.clone();
    let stun_a_stop = shutdown_rx.clone();
    let stun_b_stop = shutdown_rx.clone();
    let result = tokio::try_join!(
        async move {
            axum::serve(http, signal.router().merge(relay::router()))
                .with_graceful_shutdown(async move {
                    let _ = http_stop.changed().await;
                })
                .await
                .map_err(anyhow::Error::from)
        },
        stun::serve(stun_a, stun_a_stop),
        stun::serve(stun_b, stun_b_stop),
    );
    let _ = cleanup_task.await;
    result?;
    Ok(())
}
