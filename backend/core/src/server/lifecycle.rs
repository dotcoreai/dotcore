//! Coordinated management and inference transport shutdown.

use std::future::pending;

use super::{Server, ServerResult};

pub(super) async fn serve_transports(server: Server) -> ServerResult<()> {
    let Server {
        management,
        inference,
        private,
        private_address: _,
        shutdown,
    } = server;
    // Stop admitting inference while management drains its connections. Dropping a detached
    // transport earlier can leave its service holding the site's write lock after shutdown.
    let public = async { tokio::try_join!(management, inference).map(|_| ()) };
    let private = async {
        private.await?;
        pending::<ServerResult<()>>().await
    };
    let shutdown = async {
        shutdown.await;
        pending::<ServerResult<()>>().await
    };
    tokio::select! {
        result = public => result,
        result = private => result,
        result = shutdown => result,
    }
}

pub(super) async fn wait(mut receiver: tokio::sync::watch::Receiver<bool>) {
    if !*receiver.borrow() {
        let _ = receiver.changed().await;
    }
}
