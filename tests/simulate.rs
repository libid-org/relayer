//! `[chain] simulate_urls`: `eth_simulateV1` on two anvil forks of the node, the
//! current one used as it is, the other refreshed in the background once the current
//! is older than `simulate_max_age`. Needs `anvil` on `PATH`.

#![allow(dead_code, unused_imports)]

include!("common/onboarding.rs");

use std::time::{
    Duration,
    Instant,
};

use alloy::{
    eips::BlockId,
    rpc::{
        client::ClientBuilder,
        types::{
            simulate::{
                SimBlock,
                SimulatePayload,
            },
            state::{
                AccountOverride,
                StateOverride,
            },
            BlockOverrides,
        },
    },
    transports::http::{
        reqwest,
        Http,
    },
};
use relayer::{
    quote::Draft,
    simulate::SimulateLayer,
};

/// The node, two forks of it on their own chain id, and `key` on the node with
/// `eth_simulateV1` on the forks, as `run` builds it.
struct Forked {
    node: AnvilInstance,
    _forks: [AnvilInstance; 2],
    layer: SimulateLayer,
    p: DynProvider,
}

const FORK_CHAIN: u64 = 777;

fn forked(node: AnvilInstance, key: usize, max_age: Duration) -> Forked {
    let fork = || {
        Anvil::new()
            .fork(node.endpoint())
            .chain_id(FORK_CHAIN)
            .spawn()
    };
    let forks = [fork(), fork()];
    let layer = SimulateLayer::new(
        reqwest::Client::new(),
        node.endpoint_url(),
        [forks[0].endpoint_url(), forks[1].endpoint_url()],
        max_age,
    );
    let client = ClientBuilder::default()
        .layer(layer.clone())
        .transport(Http::new(node.endpoint_url()), true);
    client.set_poll_interval(Duration::from_millis(10));
    let signer = PrivateKeySigner::from(node.keys()[key].clone());
    let p = ProviderBuilder::new()
        .wallet(signer)
        .connect_client(client)
        .erased();
    Forked {
        node,
        _forks: forks,
        layer,
        p,
    }
}

const TO: Address = Address::repeat_byte(0x7e);

/// CHAINID and BALANCE(`TO`), simulated through `p` in a block at `time`.
async fn chain_and_balance(p: &DynProvider, time: Option<u64>) -> (u64, U256) {
    let (chain_id, balance) = (Address::repeat_byte(0xc1), Address::repeat_byte(0xba));
    let code = |hex: &str| AccountOverride {
        code: Some(Bytes::from(alloy::hex::decode(hex).unwrap())),
        ..Default::default()
    };
    let mut overrides = StateOverride::default();
    overrides.insert(chain_id, code("465f5260205ff3"));
    overrides.insert(balance, code("5f35315f5260205ff3"));
    let calls = vec![
        TransactionRequest::default().to(chain_id),
        TransactionRequest::default()
            .to(balance)
            .input(TO.into_word().to_vec().into()),
    ];
    let payload = SimulatePayload {
        block_state_calls: vec![SimBlock {
            block_overrides: time.map(|time| BlockOverrides {
                time: Some(time),
                ..Default::default()
            }),
            state_overrides: Some(overrides),
            calls,
        }],
        ..Default::default()
    };
    let blocks = p.simulate(&payload).await.unwrap();
    let word = |i: usize| U256::from_be_slice(&blocks[0].calls[i].return_data);
    (word(0).to::<u64>(), word(1))
}

/// A transfer to `TO` on the node, around the layer, as by someone else.
async fn pay(f: &Forked, wei: u64) {
    let key = PrivateKeySigner::from(f.node.keys()[2].clone());
    let p = ProviderBuilder::new()
        .wallet(key)
        .connect_http(f.node.endpoint_url());
    let sent = TransactionRequest::default().to(TO).value(U256::from(wei));
    let receipt = p.send_transaction(sent).await.unwrap().get_receipt().await;
    assert!(receipt.unwrap().status(), "sent on the node");
}

/// Waits until the layer has refreshed `n` times.
async fn refreshed(layer: &SimulateLayer, n: u64) {
    let start = Instant::now();
    while layer.refreshes() < n {
        assert!(start.elapsed() < Duration::from_secs(10), "no refresh {n}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Only `eth_simulateV1` reaches a fork, whose chain id answers it; the first waits
/// for the forks to reach the node's head, and sees a transfer made after they began.
#[tokio::test]
async fn only_eth_simulate_goes_to_a_fork_the_first_after_the_initial_refresh() {
    let f = forked(Anvil::new().spawn(), 0, Duration::from_secs(60));
    assert_eq!(
        f.p.get_chain_id().await.unwrap(),
        f.node.chain_id(),
        "read on the node"
    );
    pay(&f, 5).await;
    assert_eq!(f.layer.refreshes(), 0, "nothing simulated yet");
    let ran = chain_and_balance(&f.p, None).await;
    assert_eq!(ran, (FORK_CHAIN, U256::from(5)));
    assert_eq!(f.layer.refreshes(), 1);
}

/// A simulation uses the fork as it is: younger than the max age it does not see a
/// later transfer and starts no refresh; older, one refresh runs in the background
/// and a later simulation sees the transfer.
#[tokio::test]
async fn a_fork_is_used_as_it_is_and_refreshed_in_the_background_once_too_old() {
    let max_age = Duration::from_millis(500);
    let f = forked(Anvil::new().spawn(), 0, max_age);
    assert_eq!(chain_and_balance(&f.p, None).await.1, U256::ZERO);
    pay(&f, 5).await;
    for _ in 0..3 {
        assert_eq!(
            chain_and_balance(&f.p, None).await.1,
            U256::ZERO,
            "stale, as it is"
        );
    }
    assert_eq!(f.layer.refreshes(), 1, "no refresh while young");
    tokio::time::sleep(max_age).await;
    let _ = chain_and_balance(&f.p, None).await; // starts one refresh
    let _ = chain_and_balance(&f.p, None).await; // while it runs: no second
    refreshed(&f.layer, 2).await;
    assert_eq!(chain_and_balance(&f.p, None).await.1, U256::from(5));
    assert_eq!(f.layer.refreshes(), 2, "one refresh for both");
}

/// The fork is never ahead of the node's head the relayer reads: simulated in a block
/// one second after that head, a refreshed fork and a stale one both run, while the
/// node mines blocks seconds apart.
#[tokio::test]
async fn a_block_after_the_nodes_head_runs_on_a_fork_behind_it() {
    let max_age = Duration::from_millis(200);
    let f = forked(Anvil::new().block_time(1).spawn(), 0, max_age);
    let owner = ProviderBuilder::new().connect_http(f.node.endpoint_url());
    for n in 0..6u64 {
        let head = owner
            .get_block(BlockId::latest())
            .await
            .unwrap()
            .unwrap()
            .header;
        let ran = chain_and_balance(&f.p, Some(head.timestamp + 1)).await;
        assert_eq!(ran.0, FORK_CHAIN, "round {n}");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert!(
        f.layer.refreshes() >= 2,
        "refreshed: {}",
        f.layer.refreshes()
    );
}

/// A quote, its relay-time check and the send, with every simulation on the forks:
/// the onboarding lands on the node.
#[tokio::test]
async fn an_onboarding_lands_with_its_simulations_on_the_forks() {
    let mut o = Onboarding::new(true).await;
    let max_age = Duration::from_millis(100);
    let forks = [(); 2].map(|_| Anvil::new().fork(o._anvil.endpoint()).spawn());
    let layer = SimulateLayer::new(
        reqwest::Client::new(),
        o._anvil.endpoint_url(),
        [forks[0].endpoint_url(), forks[1].endpoint_url()],
        max_age,
    );
    let client = ClientBuilder::default()
        .layer(layer.clone())
        .transport(Http::new(o._anvil.endpoint_url()), true);
    client.set_poll_interval(Duration::from_millis(10));
    let key = PrivateKeySigner::from(o._anvil.keys()[1].clone());
    o.relayer = ProviderBuilder::new()
        .wallet(key)
        .connect_client(client)
        .erased();
    let b = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let draft = Draft {
        wallet: o.wallet,
        create: o.path().await,
        data: o.authorize(&b, None).await,
    };
    let config = o.config();
    let q = draft.quote_with(&o.relayer, &config, owing_nothing);
    let q = q.await.unwrap();
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    o.assert_onboarded(o.refund()).await;
    assert!(layer.refreshes() >= 1);
}

/// `o` with its relayer simulating on two forks of its node, kept `max_age`.
fn on_forks(
    o: &mut Onboarding,
    max_age: Duration,
) -> (SimulateLayer, [AnvilInstance; 2]) {
    let forks = [(); 2].map(|_| Anvil::new().fork(o._anvil.endpoint()).spawn());
    let layer = SimulateLayer::new(
        reqwest::Client::new(),
        o._anvil.endpoint_url(),
        [forks[0].endpoint_url(), forks[1].endpoint_url()],
        max_age,
    );
    let client = ClientBuilder::default()
        .layer(layer.clone())
        .transport(Http::new(o._anvil.endpoint_url()), true);
    client.set_poll_interval(Duration::from_millis(10));
    let key = PrivateKeySigner::from(o._anvil.keys()[1].clone());
    o.relayer = ProviderBuilder::new()
        .wallet(key)
        .connect_client(client)
        .erased();
    (layer, forks)
}

/// A batch that depends on a relay mined after the fork's block: the relayer read its
/// receipt, so the batch is simulated on a fork at or after it, quotes as on the node,
/// and lands; one refresh, which the quote waited for.
#[tokio::test]
async fn a_batch_after_a_mined_relay_is_simulated_on_a_fork_that_has_it() {
    let mut o = Onboarding::new(true).await;
    let (layer, _forks) = on_forks(&mut o, Duration::from_secs(60));
    let config = o.config();
    let b = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let draft = Draft {
        wallet: o.wallet,
        create: o.path().await,
        data: o.authorize(&b, None).await,
    };
    let q = draft
        .quote_with(&o.relayer, &config, owing_nothing)
        .await
        .unwrap();
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    o.assert_onboarded(o.refund()).await;
    assert_eq!(
        layer.refreshes(),
        1,
        "the initial one, before the onboarding"
    );

    let k = PrivateKeySigner::random();
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let b = Batch(
        vec![o.login(&key_of(&k), 2), refund],
        o.value,
        vec![&k],
        None,
    );
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: o.authorize(&b, None).await,
    };
    let forked = draft
        .quote_with(&o.relayer, &config, owing_nothing)
        .await
        .unwrap();
    assert_eq!(layer.refreshes(), 2, "waited for one refresh");
    let key = PrivateKeySigner::from(o._anvil.keys()[1].clone());
    let node = ProviderBuilder::new()
        .wallet(key)
        .connect_http(o._anvil.endpoint_url())
        .erased();
    let on_node = draft
        .quote_with(&node, &config, owing_nothing)
        .await
        .unwrap();
    assert_eq!(
        (forked.gas_limit, &forked.call_gas),
        (on_node.gas_limit, &on_node.call_gas),
        "quoted as on the node"
    );
    let data = o.authorize(&b, Some(&forked.call_gas)).await;
    assert!(o
        .send(&o.request_at(&data, forked.gas_limit).await)
        .await
        .status());
}
