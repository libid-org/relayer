//! `[chain] simulate_by = "eth_call"`: calls measured by a contract an `eth_call`
//! override places at the relayer's address, against anvil's own `eth_simulateV1`.
//! Needs `anvil` on `PATH`; the ignored one, Eden testnet.

#![allow(dead_code, unused_imports)]

include!("common/onboarding.rs");

use alloy::{
    eips::BlockId,
    rpc::types::{
        simulate::{
            SimBlock,
            SimCallResult,
            SimulatePayload,
        },
        BlockOverrides,
    },
};
use relayer::{
    config::SimulateBy,
    measure::measure,
    quote::{
        Draft,
        Quote,
    },
};

/// What the relayer's own code costs a refund to it: a call to an account without
/// code runs nothing.
const REFUND: u64 = 19;

/// A flow's batch, and the refunds it pays.
type Flow<'a> = (&'static str, Batch<'a>);

impl Onboarding {
    /// The batches of a wallet that K onboarded: a new device's login, K adding a
    /// session, and K repaying, each with a refund.
    fn later<'a>(
        &'a self,
        device: &'a PrivateKeySigner,
        identity: B256,
    ) -> Vec<Flow<'a>> {
        let refund = || self.repay(self.value + U256::from(CLAIMED / 100));
        let added = Bytes::from([0x5e; 20]);
        let add = IWebWallet::addSessionCall::new((identity, added, admin()));
        let add = call(self.wallet, U256::ZERO, add.abi_encode());
        let login = self.login(&key_of(device), 2);
        vec![
            (
                "sign-in",
                Batch(vec![login, refund()], self.value, vec![device], None),
            ),
            (
                "addSession",
                Batch(vec![add, refund()], U256::ZERO, vec![&self.k], None),
            ),
            (
                "repay",
                Batch(vec![refund()], U256::ZERO, vec![&self.k], None),
            ),
        ]
    }

    async fn identity_of_k(&self) -> B256 {
        let wallet = IWebWallet::new(self.wallet, &self.owner);
        wallet
            .sessionOf(key_of(&self.k))
            .call()
            .await
            .unwrap()
            .identity
    }

    async fn draft(&self, b: &Batch<'_>) -> Draft {
        Draft {
            wallet: self.wallet,
            create: self.path().await,
            data: self.authorize(b, None).await,
        }
    }

    fn by_call(&self) -> Config {
        Config {
            simulate_by: SimulateBy::EthCall,
            ..self.config()
        }
    }

    /// `b`'s draft, its cuts and its signed batch, as the relayer calls them.
    async fn runs(&self, b: &Batch<'_>) -> Vec<TransactionRequest> {
        let mut runs = vec![];
        for (n, signed) in [
            (b.0.len(), false),
            (0, false),
            (1, false),
            (b.0.len(), true),
        ] {
            let cut = Batch(b.0[..n].to_vec(), b.1, b.2.clone(), None);
            let floors = vec![1; n];
            let data = self.authorize(&cut, signed.then_some(&floors[..])).await;
            let mut tx = self.outer(&data, b.1).await;
            tx.gas = None;
            runs.push(tx);
        }
        runs
    }

    /// Each of `txs` alone in a block at `time`, with anvil's `eth_simulateV1`.
    async fn simulate_v1(
        &self,
        txs: &[TransactionRequest],
        time: u64,
    ) -> Vec<SimCallResult> {
        let mut runs = vec![];
        for tx in txs {
            let payload = SimulatePayload {
                block_state_calls: vec![SimBlock {
                    block_overrides: Some(at(time)),
                    calls: vec![tx.clone()],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut run = self.owner.simulate(&payload).await.unwrap()[0]
                .calls
                .remove(0);
            // anvil gives a revert's data in the error.
            if let Some(data) = run.error.as_ref().and_then(|e| e.data.clone()) {
                run.return_data = data;
            }
            runs.push(run);
        }
        runs
    }
}

fn at(time: u64) -> BlockOverrides {
    BlockOverrides {
        time: Some(time),
        ..Default::default()
    }
}

/// `measured` is what `simulated` reports: status, return data, and the peak gas, but
/// for [`REFUND`] for each refund that ran.
fn assert_same(
    label: &str,
    measured: &SimCallResult,
    simulated: &SimCallResult,
    refunds: u64,
) {
    assert_eq!(measured.status, simulated.status, "{label}");
    assert_eq!(measured.return_data, simulated.return_data, "{label}");
    let peak = simulated.max_used_gas.unwrap_or(simulated.gas_used);
    let extra = measured.gas_used - peak;
    assert_eq!(
        extra,
        REFUND * refunds,
        "{label}: {} for {peak}",
        measured.gas_used
    );
}

/// Every run of the four flows, in one `eth_call` a flow: the draft, its cuts and the
/// signed batch, which succeeds without touching the next run's state.
#[tokio::test]
async fn a_measured_call_is_what_eth_simulate_reports() {
    let o = Onboarding::new(true).await;
    let onboarding = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let compare = async |label: &str, b: &Batch<'_>| {
        let (txs, time) = (o.runs(b).await, o.now().await + 5);
        let latest = BlockId::latest();
        let measured = measure(&o.relayer, o.relayer_address, &txs, time, latest).await;
        let simulated = o.simulate_v1(&txs, time).await;
        let measured = measured.unwrap();
        assert_eq!(measured.len(), 4);
        assert!(
            measured[3].status && !measured[0].status,
            "{label}: signed, not drafted"
        );
        for (i, (m, s)) in measured.iter().zip(&simulated).enumerate() {
            let ran = [b.0.len(), 0, 1, b.0.len()][i];
            let refunds = b.0[..ran].iter().filter(|e| e.target == o.relayer_address);
            assert_same(&format!("{label} run {i}"), m, s, refunds.count() as u64);
        }
    };
    compare("onboarding", &onboarding).await;
    let data = o.authorize(&onboarding, Some(&[CALL_GAS; 4])).await;
    o.land(&data, o.value).await;
    let device = PrivateKeySigner::random();
    for (label, b) in o.later(&device, o.identity_of_k().await) {
        compare(label, &b).await;
    }
}

/// A call to no code costs its intrinsic gas, a transfer or not, and at least its
/// EIP-7623 floor.
#[tokio::test]
async fn an_empty_call_costs_its_intrinsic_gas() {
    let o = Onboarding::new(false).await;
    let to = o._anvil.addresses()[5];
    let tx = |value: u64, input: Vec<u8>| {
        TransactionRequest::default()
            .from(o.relayer_address)
            .to(to)
            .value(U256::from(value))
            .input(input.into())
    };
    let txs = [tx(0, vec![]), tx(7, vec![]), tx(0, vec![1; 100])];
    let time = o.now().await + 5;
    let runs =
        measure(&o.relayer, o.relayer_address, &txs, time, BlockId::latest()).await;
    let used: Vec<_> = runs.unwrap().iter().map(|r| r.gas_used).collect();
    assert_eq!(used, [21_000, 21_000, 25_000]);
}

/// A quote by `eth_call` is the quote by `eth_simulateV1`, but for the refund's few
/// gas, and what it quotes passes the relayer's check and lands.
#[tokio::test]
async fn a_quote_by_eth_call_lands() {
    let o = Onboarding::new(true).await;
    let (by_call, by_simulate) = (o.by_call(), o.config());
    let compare = async |label: &str, b: &Batch<'_>| {
        let draft = o.draft(b).await;
        let called = draft.quote_with(&o.relayer, &by_call, owing_nothing).await;
        let simulated = draft
            .quote_with(&o.relayer, &by_simulate, owing_nothing)
            .await;
        let (called, simulated) = (called.unwrap(), simulated.unwrap());
        close(label, &called, &simulated);
        let data = o.authorize(b, Some(&called.call_gas)).await;
        let request = o.request_at(&data, called.gas_limit).await;
        let r = Relayer::start(o.relayer.clone(), by_call.clone(), &db("by-call")).await;
        let r = r.map_err(|e| e.to_string()).unwrap();
        let id = r.relay(&request).await.unwrap();
        o.settle(&r, id, included).await;
    };
    let started = relayer::startup::check(&o.relayer, &by_call, o.relayer_address).await;
    started.expect("the startup check runs its two calls by eth_call");
    let onboarding = Batch(o.onboarding(), o.value, vec![&o.k], None);
    compare("onboarding", &onboarding).await;
    let device = PrivateKeySigner::random();
    for (label, b) in o.later(&device, o.identity_of_k().await) {
        compare(label, &b).await;
    }
}

/// `called` is `simulated` but for up to 1.25 × [`REFUND`] a floor and as much a limit.
fn close(label: &str, called: &Quote, simulated: &Quote) {
    assert_eq!(called.call_gas.len(), simulated.call_gas.len());
    let each = called.call_gas.iter().zip(&simulated.call_gas);
    let limits = (&called.gas_limit, &simulated.gas_limit);
    for (c, s) in each.chain([limits]) {
        assert!(
            (*s..=s + 60).contains(c),
            "{label}: {called:?} for {simulated:?}"
        );
    }
    // The refund's few gas more tell the measured quote from the simulated one.
    assert!(
        called.call_gas.last() > simulated.call_gas.last(),
        "{label}"
    );
}

/// A node that ignores an override answers with something else than the measurement:
/// a node error, never a quote.
#[tokio::test]
async fn a_node_that_ignores_an_override_is_refused() {
    let o = Onboarding::new(false).await;
    let tx = TransactionRequest::default()
        .from(o.relayer_address)
        .to(o._anvil.addresses()[5]);
    for (ignored, named) in [(2, "code override"), (3, "time override")] {
        let client = alloy::rpc::client::ClientBuilder::default()
            .layer(Ignores(ignored))
            .http(o._anvil.endpoint_url());
        let deaf = ProviderBuilder::new().connect_client(client);
        let time = o.now().await + 5;
        let (relayer, txs) = (o.relayer_address, [tx.clone()]);
        let refused = measure(&deaf, relayer, &txs, time, BlockId::latest()).await;
        let refused = format!("{:?}", refused.unwrap_err());
        assert!(refused.contains(named), "{refused}");
    }
}

/// More value than the relayer holds runs no call: a node error.
#[tokio::test]
async fn a_call_that_cannot_be_made_is_a_node_error() {
    let o = Onboarding::new(false).await;
    let held = o.owner.get_balance(o.relayer_address).await.unwrap();
    let tx = TransactionRequest::default()
        .from(o.relayer_address)
        .to(o._anvil.addresses()[5])
        .value(held + U256::from(1));
    let time = o.now().await + 5;
    let refused = measure(
        &o.relayer,
        o.relayer_address,
        &[tx],
        time,
        BlockId::latest(),
    )
    .await;
    assert!(matches!(refused, Err(Refusal::Node(_))), "{refused:?}");
}

/// Drops the parameters of an `eth_call` from the `.0`th on.
#[derive(Clone)]
struct Ignores(usize);

impl<S> tower::Layer<S> for Ignores {
    type Service = Ignoring<S>;

    fn layer(&self, node: S) -> Ignoring<S> {
        Ignoring(node, self.0)
    }
}

#[derive(Clone)]
struct Ignoring<S>(S, usize);

use alloy::rpc::json_rpc::{
    Id,
    Request as RpcRequest,
    RequestPacket,
};

impl<S: tower::Service<RequestPacket>> tower::Service<RequestPacket> for Ignoring<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, packet: RequestPacket) -> S::Future {
        let n = self.1;
        self.0.call(edited(packet, |params| params.truncate(n)))
    }
}

/// `packet` with an `eth_call`'s parameters edited.
fn edited(
    packet: RequestPacket,
    edit: impl FnOnce(&mut Vec<serde_json::Value>),
) -> RequestPacket {
    let RequestPacket::Single(r) = &packet else {
        return packet;
    };
    if r.method() != "eth_call" {
        return packet;
    }
    let mut params: Vec<serde_json::Value> =
        serde_json::from_str(r.params().unwrap().get()).unwrap();
    edit(&mut params);
    let id: Id = r.id().clone();
    RequestPacket::Single(RpcRequest::new("eth_call", id, params).serialize().unwrap())
}
