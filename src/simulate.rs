//! `[chain] simulate_urls`: two anvil forks of `rpc_url` that serve `eth_simulateV1`
//! for a node that does not. Only that method goes there, to the current fork as it
//! is. Once the current fork is older than `simulate_max_age`, a simulation starts
//! one refresh in the background: the other fork is reset to the block the node
//! reports, then becomes current. So a simulation never waits for a reset, except
//! the first, for the initial one, and the fork is never ahead of the node's head.
//! Its state may be up to the max age, plus a reset, old.

use std::{
    sync::{
        atomic::{
            AtomicBool,
            AtomicU64,
            AtomicUsize,
            Ordering,
        },
        Arc,
        Mutex,
    },
    task::{
        Context,
        Poll,
    },
    time::{
        Duration,
        Instant,
    },
};

use alloy::{
    primitives::U64,
    rpc::{
        client::RpcClient,
        json_rpc::{
            RequestPacket,
            ResponsePacket,
        },
    },
    transports::{
        http::{
            reqwest,
            Http,
        },
        TransportError,
        TransportFut,
    },
};
use serde_json::json;
use tokio::sync::OnceCell;
use tower::{
    Layer,
    Service,
};

const SIMULATE: &str = "eth_simulateV1";

/// Sends `eth_simulateV1` to two anvil forks of the node at `node`.
#[derive(Clone)]
pub struct SimulateLayer {
    shared: Arc<Shared>,
}

struct Shared {
    node: RpcClient,
    forks: [Fork; 2],
    current: AtomicUsize,
    /// When the current fork's block was read from the node.
    read_at: Mutex<Option<Instant>>,
    refreshing: AtomicBool,
    initial: OnceCell<()>,
    max_age: Duration,
    refreshes: AtomicU64,
}

struct Fork {
    http: Http<reqwest::Client>,
    rpc: RpcClient,
}

impl SimulateLayer {
    /// The forks at `forks` of the node at `node`, reached with `http`, the current
    /// one refreshed once older than `max_age`.
    pub fn new(
        http: reqwest::Client,
        node: reqwest::Url,
        forks: [reqwest::Url; 2],
        max_age: Duration,
    ) -> Self {
        let fork = |url| {
            let http = Http::with_client(http.clone(), url);
            Fork {
                rpc: RpcClient::new(http.clone(), false),
                http,
            }
        };
        let node = RpcClient::new(Http::with_client(http.clone(), node), false);
        let shared = Shared {
            node,
            forks: forks.map(fork),
            current: AtomicUsize::new(0),
            read_at: Mutex::new(None),
            refreshing: AtomicBool::new(false),
            initial: OnceCell::new(),
            max_age,
            refreshes: AtomicU64::new(0),
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    /// The refreshes done, the initial one included.
    pub fn refreshes(&self) -> u64 {
        self.shared.refreshes.load(Ordering::Relaxed)
    }
}

impl Shared {
    /// Reset fork `i` to the block the node reports, then make it current.
    async fn refresh(&self, i: usize) -> Result<(), TransportError> {
        let read_at = Instant::now();
        let head: U64 = self.node.request_noparams("eth_blockNumber").await?;
        let to = json!({"forking": {"blockNumber": head}});
        let _: serde_json::Value =
            self.forks[i].rpc.request("anvil_reset", (to,)).await?;
        *self.read_at.lock().expect("unpoisoned") = Some(read_at);
        self.current.store(i, Ordering::Release);
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn stale(&self) -> bool {
        let read_at = *self.read_at.lock().expect("unpoisoned");
        read_at.is_none_or(|at| at.elapsed() > self.max_age)
    }

    /// One refresh of the fork not in use, in the background, unless one runs.
    fn refresh_behind(self: &Arc<Self>) {
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let other = 1 - shared.current.load(Ordering::Acquire);
            if let Err(e) = shared.refresh(other).await {
                tracing::warn!("refreshing the simulation fork failed: {e}");
            }
            shared.refreshing.store(false, Ordering::Release);
        });
    }
}

impl<S> Layer<S> for SimulateLayer {
    type Service = Routed<S>;

    fn layer(&self, node: S) -> Self::Service {
        Routed {
            node,
            forks: Arc::clone(&self.shared),
        }
    }
}

/// The node, with `eth_simulateV1` routed to the forks.
#[derive(Clone)]
pub struct Routed<S> {
    node: S,
    forks: Arc<Shared>,
}

impl<S> Service<RequestPacket> for Routed<S>
where
    S: Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = TransportError,
            Future = TransportFut<'static>,
        > + Send
        + 'static,
{
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.node.poll_ready(cx)
    }

    fn call(&mut self, packet: RequestPacket) -> Self::Future {
        let simulate =
            matches!(&packet, RequestPacket::Single(r) if r.method() == SIMULATE);
        if !simulate {
            return self.node.call(packet);
        }
        let forks = Arc::clone(&self.forks);
        Box::pin(async move {
            forks.initial.get_or_try_init(|| forks.refresh(0)).await?;
            if forks.stale() {
                forks.refresh_behind();
            }
            let i = forks.current.load(Ordering::Acquire);
            forks.forks[i].http.clone().call(packet).await
        })
    }
}
