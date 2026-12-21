//! `[chain] simulate_urls`: two anvil forks of `rpc_url` that serve `eth_simulateV1`
//! for a node that does not. Only that method goes there, to the current fork as it
//! is. Once the current fork is older than `simulate_max_age`, a simulation starts
//! one refresh in the background: the other fork is reset to the block the node
//! reports, then becomes current. So a simulation never waits for a reset, except
//! the first, for the initial one, and the fork is never ahead of the node's head.
//! Its state may be up to the max age, plus a reset, old, except a mined
//! transaction's whose receipt was read through the layer, as the relayer reads its
//! own: a simulation waits until the current fork has that block.

use std::{
    sync::{
        atomic::{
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
            ResponsePayload,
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
use tokio::sync::{
    Mutex as AsyncMutex,
    OnceCell,
};
use tower::{
    Layer,
    Service,
};

const SIMULATE: &str = "eth_simulateV1";
const RECEIPT: &str = "eth_getTransactionReceipt";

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
    /// Held by the refresh that runs.
    refreshing: Arc<AsyncMutex<()>>,
    initial: OnceCell<()>,
    /// The highest block of a mined receipt read through the layer.
    mined: AtomicU64,
    max_age: Duration,
    refreshes: AtomicU64,
}

struct Fork {
    http: Http<reqwest::Client>,
    rpc: RpcClient,
    /// The block it was reset to.
    block: AtomicU64,
    /// Simulations running on it.
    users: AtomicUsize,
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
                block: AtomicU64::new(0),
                users: AtomicUsize::new(0),
            }
        };
        let node = RpcClient::new(Http::with_client(http.clone(), node), false);
        let shared = Shared {
            node,
            forks: forks.map(fork),
            current: AtomicUsize::new(0),
            read_at: Mutex::new(None),
            refreshing: Arc::new(AsyncMutex::new(())),
            initial: OnceCell::new(),
            mined: AtomicU64::new(0),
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
    /// Reset fork `i` to the block the node reports, once no simulation runs on it,
    /// then make it current. Its caller holds `refreshing`.
    async fn refresh(&self, i: usize) -> Result<(), TransportError> {
        let fork = &self.forks[i];
        while fork.users.load(Ordering::Acquire) > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let read_at = Instant::now();
        let head: U64 = self.node.request_noparams("eth_blockNumber").await?;
        let to = json!({"forking": {"blockNumber": head}});
        let _: serde_json::Value = fork.rpc.request("anvil_reset", (to,)).await?;
        fork.block.store(head.to(), Ordering::Release);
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
        let Ok(held) = Arc::clone(&self.refreshing).try_lock_owned() else {
            return;
        };
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let other = 1 - shared.current.load(Ordering::Acquire);
            if let Err(e) = shared.refresh(other).await {
                tracing::warn!("refreshing the simulation fork failed: {e}");
            }
            drop(held);
        });
    }

    /// Until the current fork has the highest mined block read, refresh the other,
    /// one refresh at a time.
    async fn reach_mined(&self) -> Result<(), TransportError> {
        let behind = || {
            let current = &self.forks[self.current.load(Ordering::Acquire)];
            current.block.load(Ordering::Acquire) < self.mined.load(Ordering::Acquire)
        };
        while behind() {
            let _held = self.refreshing.lock().await;
            if behind() {
                self.refresh(1 - self.current.load(Ordering::Acquire))
                    .await?;
            }
        }
        Ok(())
    }

    /// The current fork, counted as in use until the returned guard drops.
    fn use_current(&self) -> InUse<'_> {
        loop {
            let i = self.current.load(Ordering::Acquire);
            self.forks[i].users.fetch_add(1, Ordering::AcqRel);
            if self.current.load(Ordering::Acquire) == i {
                return InUse(&self.forks[i]);
            }
            self.forks[i].users.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Raise `mined` to the block of a mined receipt in `response`.
    fn saw(&self, response: &ResponsePacket) {
        let ResponsePacket::Single(response) = response else {
            return;
        };
        let ResponsePayload::Success(receipt) = &response.payload else {
            return;
        };
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Mined {
            block_number: Option<U64>,
        }
        let mined = serde_json::from_str::<Option<Mined>>(receipt.get());
        if let Ok(Some(Mined {
            block_number: Some(block),
        })) = mined
        {
            self.mined.fetch_max(block.to(), Ordering::AcqRel);
        }
    }
}

/// A fork a simulation runs on.
struct InUse<'a>(&'a Fork);

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        self.0.users.fetch_sub(1, Ordering::AcqRel);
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
        let method = match &packet {
            RequestPacket::Single(r) => r.method(),
            RequestPacket::Batch(_) => "",
        };
        let forks = Arc::clone(&self.forks);
        if method == RECEIPT {
            let read = self.node.call(packet);
            return Box::pin(async move {
                let response = read.await?;
                forks.saw(&response);
                Ok(response)
            });
        }
        if method != SIMULATE {
            return self.node.call(packet);
        }
        Box::pin(async move {
            let initial = async {
                let _held = forks.refreshing.lock().await;
                forks.refresh(0).await
            };
            forks.initial.get_or_try_init(|| initial).await?;
            forks.reach_mined().await?;
            if forks.stale() {
                forks.refresh_behind();
            }
            let fork = forks.use_current();
            fork.0.http.clone().call(packet).await
        })
    }
}
