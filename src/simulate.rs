//! `[chain] simulate_url`: a fork that serves `eth_simulateV1` for a node that does
//! not. Only that method goes there, one at a time, each after the fork is reset to
//! its upstream's latest block; everything else stays on `rpc_url`.

use std::{
    sync::Arc,
    task::{
        Context,
        Poll,
    },
};

use alloy::{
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
use tokio::sync::Mutex;
use tower::{
    Layer,
    Service,
};

const SIMULATE: &str = "eth_simulateV1";

/// Sends `eth_simulateV1` to an anvil fork at `url`, reset before each.
#[derive(Clone)]
pub struct SimulateLayer {
    fork: Http<reqwest::Client>,
    reset: RpcClient,
    one_at_a_time: Arc<Mutex<()>>,
}

impl SimulateLayer {
    /// The fork at `url`, reached with `http`.
    pub fn new(http: reqwest::Client, url: reqwest::Url) -> Self {
        let fork = Http::with_client(http, url);
        Self {
            reset: RpcClient::new(fork.clone(), false),
            fork,
            one_at_a_time: Arc::default(),
        }
    }
}

impl<S> Layer<S> for SimulateLayer {
    type Service = Routed<S>;

    fn layer(&self, node: S) -> Self::Service {
        Routed {
            node,
            fork: self.clone(),
        }
    }
}

/// The node, with `eth_simulateV1` routed to the fork.
#[derive(Clone)]
pub struct Routed<S> {
    node: S,
    fork: SimulateLayer,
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
        let SimulateLayer {
            mut fork,
            reset,
            one_at_a_time,
        } = self.fork.clone();
        Box::pin(async move {
            // A reset during another's simulation would change its state.
            let _held = one_at_a_time.lock().await;
            let _: serde_json::Value = reset
                .request("anvil_reset", (json!({"forking": {}}),))
                .await?;
            fork.call(packet).await
        })
    }
}
