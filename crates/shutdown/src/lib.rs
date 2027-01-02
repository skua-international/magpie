//! Exiting on SIGTERM, for every service that serves HTTP.
//!
//! Each service is PID 1 in its container, and the kernel drops a signal
//! sent to PID 1 unless the process installed a handler for it. Without
//! one, kubelet's SIGTERM does nothing and every rollout, drain or host
//! reboot waits out the whole grace period before a SIGKILL.
//!
//! Call [`Shutdown::listen`] first thing in `main`, and serve through
//! [`Shutdown::serve`]. A signal during startup exits at once, since
//! nothing has been accepted yet. Once serving, it stops accepting,
//! closes idle connections and lets open requests finish within [`DRAIN`].

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::{info, warn};

/// How long open requests get to finish. A graceful shutdown waits for
/// them forever by default, so one stalled client would be enough to get
/// the process SIGKILLed anyway.
const DRAIN: Duration = Duration::from_secs(10);

/// When the process exits no matter what. Returning from `main` still
/// waits for blocking tasks (a DNS lookup, a file operation) and for a
/// last trace export, and none of those has a deadline of its own. Under
/// Kubernetes' default grace period of 30s.
const HARD_LIMIT: Duration = Duration::from_secs(20);

pub struct Shutdown {
    requested: watch::Receiver<bool>,
    serving: Arc<AtomicBool>,
    drain: Duration,
}

impl Shutdown {
    /// Installs the SIGTERM and SIGINT handlers. Must be called from
    /// within a Tokio runtime.
    pub fn listen() -> io::Result<Self> {
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;
        let (tx, requested) = watch::channel(false);
        let serving = Arc::new(AtomicBool::new(false));

        tokio::spawn({
            let serving = serving.clone();
            async move {
                tokio::select! {
                    _ = sigterm.recv() => {}
                    _ = sigint.recv() => {}
                }
                if !serving.load(Ordering::SeqCst) {
                    std::process::exit(0);
                }
                info!("received shutdown signal, shutting down gracefully");
                // A thread, not a task: it has to outlive the runtime.
                std::thread::spawn(|| {
                    std::thread::sleep(HARD_LIMIT);
                    eprintln!("still running {HARD_LIMIT:?} after the shutdown signal, exiting");
                    std::process::exit(1);
                });
                let _ = tx.send(true);
            }
        });

        Ok(Self {
            requested,
            serving,
            drain: DRAIN,
        })
    }

    /// Resolves once a shutdown has been requested.
    pub fn requested(&self) -> impl Future<Output = ()> + Send + Sync + 'static {
        let mut requested = self.requested.clone();
        async move {
            // An error means the signal task is gone without having
            // signalled, which is no reason to shut down.
            if requested.wait_for(|requested| *requested).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Serves `app` until a shutdown is requested and the open requests
    /// are done, or [`DRAIN`] has passed.
    pub async fn serve(self, listener: TcpListener, app: Router) -> io::Result<()> {
        self.serve_with(listener, app, async {}).await
    }

    /// Like [`Shutdown::serve`], and waits for `background` under the same
    /// deadline. `background` has to end by itself after
    /// [`Shutdown::requested`] resolves.
    pub async fn serve_with(
        self,
        listener: TcpListener,
        app: Router,
        background: impl Future<Output = ()>,
    ) -> io::Result<()> {
        self.serving.store(true, Ordering::SeqCst);

        let server = axum::serve(listener, app).with_graceful_shutdown(self.requested());
        let work = async {
            let (served, ()) = tokio::join!(server, background);
            served
        };
        let deadline = async {
            self.requested().await;
            tokio::time::sleep(self.drain).await;
        };
        tokio::select! {
            served = work => served,
            () = deadline => {
                warn!("still busy after {:?}, exiting anyway", self.drain);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    use super::*;

    const TEST_DRAIN: Duration = Duration::from_secs(1);

    /// A server with a handler that takes `handler_time`, a request to it
    /// already in flight, and the sender that requests the shutdown.
    async fn in_flight(
        handler_time: Duration,
        background: impl Future<Output = ()> + Send + 'static,
    ) -> (TcpStream, watch::Sender<bool>, JoinHandle<io::Result<()>>) {
        let (tx, requested) = watch::channel(false);
        let shutdown = Shutdown {
            requested,
            serving: Arc::default(),
            drain: TEST_DRAIN,
        };
        let (started_tx, mut started) = watch::channel(false);
        let app = Router::new().route(
            "/",
            get(move || async move {
                started_tx.send_replace(true);
                tokio::time::sleep(handler_time).await;
                "done"
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(shutdown.serve_with(listener, app, background));

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        started.wait_for(|started| *started).await.unwrap();
        (client, tx, server)
    }

    #[tokio::test]
    async fn an_open_request_finishes_before_the_server_returns() {
        let (mut client, tx, server) = in_flight(Duration::from_millis(200), async {}).await;
        tx.send_replace(true);
        server.await.unwrap().unwrap();

        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.ends_with("done"), "{response}");
    }

    #[tokio::test]
    async fn a_request_that_never_ends_is_cut_at_the_deadline() {
        let (_client, tx, server) = in_flight(Duration::from_secs(3600), async {}).await;
        let start = Instant::now();
        tx.send_replace(true);
        tokio::time::timeout(TEST_DRAIN * 5, server)
            .await
            .expect("the drain has to be bounded")
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= TEST_DRAIN);
    }

    #[tokio::test]
    async fn background_work_is_cut_at_the_same_deadline() {
        let (_client, tx, server) = in_flight(Duration::ZERO, std::future::pending()).await;
        tx.send_replace(true);
        tokio::time::timeout(TEST_DRAIN * 5, server)
            .await
            .expect("the drain has to be bounded")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn keeps_serving_until_asked_to_stop() {
        let (_client, _tx, server) = in_flight(Duration::ZERO, async {}).await;
        tokio::time::sleep(TEST_DRAIN * 2).await;
        assert!(!server.is_finished());
    }
}
