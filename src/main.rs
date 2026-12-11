mod cache_store;
mod config;
mod coordinator;
mod error;
mod logging;
mod pdf;
mod routes;
mod server;
mod service;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod upstream;

fn main() -> anyhow::Result<()> {
    logging::configure()?;
    let root = server::project_root()?;
    let cfg = config::Config::load(root)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(8)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let address = format!("{}:{}", cfg.host, cfg.port);
        let connection_limit = cfg.connection_limit;
        let idle_timeout = cfg.timeout + std::time::Duration::from_secs(60);
        let startup=serde_json::json!({"engine":"rust","address":address,"pdf_dir":cfg.pdf,"source_dir":cfg.source,"connections":cfg.connection_limit,"decode_threads":cfg.decode_threads,"generation_workers":cfg.generation});
        let state = service::Service::new(cfg).await?;
        let listener = tokio::net::TcpListener::bind(&address).await?;
        let listener = server::LimitedListener::new(listener, connection_limit, idle_timeout);
        logging::info("SERVER","服务启动",startup);
        axum::serve(listener, routes::router(state.clone()))
            .with_graceful_shutdown(async {
                server::shutdown_signal().await;
            })
            .await?;
        state.flush().await?;
        Ok(())
    })
}
