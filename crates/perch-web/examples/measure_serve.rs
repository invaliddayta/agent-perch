//! Measurement harness: `measure_serve <home> <dist> <port>` serves a seeded home with the full
//! background work on (hardware sampling, spend index, dead-agent checks), but no TLS, no
//! tailscale and offline usage readings. Used for the idle-RSS and `/api/events` latency numbers.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("MEASURE_NO_TUNE").is_none() {
        perch_web::tune_allocator();
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let [_, home, dist, port] = &a[..] else {
        return Err("usage: measure_serve <home> <dist> <port>".into());
    };
    let home = std::path::PathBuf::from(home);
    let mut cfg = perch_web::ServerConfig::from_env(&home);
    cfg.tls_fetch = false;
    cfg.usage_offline = true;
    let opts = perch_web::WebOptions {
        home,
        dist: dist.into(),
        listen: vec![format!("127.0.0.1:{port}").parse()?],
        tls: None,
        hostnames: vec![],
    };
    let running = perch_web::start(opts, cfg).await?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    term.recv().await;
    running.shutdown().await;
    Ok(())
}
