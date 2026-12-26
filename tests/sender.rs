//! The relayer on anvil: a real SQLite file and `flock` under `CARGO_TARGET_TMPDIR`; a
//! restart drops the instance and starts another on the same file. Needs `anvil` on
//! `PATH`.

#![allow(dead_code, unused_imports, clippy::unneeded_struct_pattern)]

include!("common/onboarding.rs");

type Rel = Relayer<DynProvider>;

use std::{
    sync::atomic::AtomicU8,
    time::Duration,
};

use alloy::eips::BlockId;
use relayer::relay::Stop;

impl Onboarding {
    /// The onboarding relayed, signed to expire `secs` after the latest block.
    async fn onboard(
        &self,
        r: &Relayer<impl Provider>,
        secs: u64,
    ) -> Result<B256, Refusal> {
        let (now, calls) = (self.now().await, encode_executions(&self.onboarding()));
        let data = self.sign_until(calls, self.value, now, now + secs);
        r.relay(&self.request(data)).await
    }

    /// A batch of the onboarded wallet repaying the refund, signed by its session K.
    async fn session_request(&self) -> Request {
        let b = Batch(
            vec![self.repay(self.refund())],
            U256::ZERO,
            vec![&self.k],
            None,
        );
        let data = self.authorize(&b, Some(&[50_000])).await;
        Request {
            create: None,
            gas_limit: self.limit(&data, U256::ZERO).await,
            ..self.request(data)
        }
    }

    /// The onboarding relayed by `r`, signed to expire at the latest a relay accepts.
    async fn queue(&self, r: &Relayer<impl Provider>) -> B256 {
        let request = self.request_for(&self.onboarding()).await;
        r.relay(&request).await.unwrap()
    }

    async fn receipt(&self, hash: B256) -> TransactionReceipt {
        let receipt = self.owner.get_transaction_receipt(hash).await;
        receipt.unwrap().unwrap()
    }

    /// A relayer whose provider is armed with the mode it returns, at first none.
    async fn armable(&self, path: &Path) -> (Relayer<Racing>, std::sync::Arc<AtomicU8>) {
        let mode = std::sync::Arc::new(AtomicU8::new(0));
        let racing = Racing(self.relayer.clone(), mode.clone());
        (
            Relayer::start(racing, self.config(), path).await.unwrap(),
            mode,
        )
    }

    /// A relayer whose provider is armed with `mode`.
    async fn racing(&self, mode: u8, name: &str) -> Relayer<Racing> {
        let racing = Racing(self.relayer.clone(), std::sync::Arc::new(mode.into()));
        let path = db(name);
        Relayer::start(racing, self.config(), &path).await.unwrap()
    }

    async fn mined(&self, hash: B256) -> bool {
        let receipt = self.owner.get_transaction_receipt(hash).await;
        receipt.unwrap().is_some()
    }

    async fn base_fee(&self, fee: u128) {
        let next = self.owner.anvil_set_next_block_base_fee_per_gas(fee);
        next.await.unwrap();
    }

    /// Mine one block at `time`, with the base fee set first when given.
    async fn mine_at(&self, time: u64, base_fee: Option<u128>) {
        if let Some(fee) = base_fee {
            self.base_fee(fee).await;
        }
        self.owner
            .anvil_set_next_block_timestamp(time)
            .await
            .unwrap();
        self.owner.evm_mine(None).await.unwrap();
    }

    /// The refund covers each send attempt: `gasLimit × maxFeePerGas + l1 ≤ R − value`.
    /// A cancel, a self-send, is outside it.
    async fn assert_within_refund(&self, hashes: &[B256], l1: U256) {
        for hash in hashes {
            let t = self.tx(*hash).await.inner;
            let fee = U256::from(t.gas_limit()) * U256::from(t.max_fee_per_gas());
            let send = t.to() != Some(self.relayer_address);
            assert!(
                !send || fee + l1 <= self.refund() - self.value,
                "above R - value: {fee}"
            );
        }
    }

    /// A transaction on the relayer's key that the relayer did not send.
    async fn foreign(&self) {
        let to_self = TransactionRequest::default().with_to(self.relayer_address);
        let sent = self.relayer.send_transaction(to_self).await.unwrap();
        assert!(sent.get_receipt().await.unwrap().status());
    }

    /// Sent with automine off at a fresh block, then priced out by the base fee: still
    /// pending as its window ends, and not cancelled before.
    /// Its cap is `m` percent of the pinned base fee, at least the window's growth.
    async fn priced_out(&self, r: &Rel, m: u128) -> (B256, Request, Transaction, Bytes) {
        self.owner.anvil_set_auto_mine(false).await.unwrap();
        let request = self.request_for(&self.onboarding()).await;
        let id = r.relay(&request).await.unwrap();
        let pinned = self.owner.get_block_by_number(Default::default()).await;
        let pinned = pinned.unwrap().unwrap().header;
        let late = pinned.timestamp + self.config().inclusion_window.as_secs();
        r.tick().await.unwrap();
        let report = r.status(id).await.unwrap();
        assert!(matches!(report.status, Status::Sent), "{:?}", report.status);
        let hash = report.tx_hashes[0];
        let raw = self.owner.get_raw_transaction_by_hash(hash).await.unwrap();
        let tx = self.tx(hash).await;
        self.assert_within_refund(&[hash], U256::ZERO).await;
        let base = u128::from(pinned.base_fee_per_gas.unwrap());
        let bound = (base * m / 100).max(relayer::config::Eip1559::L1.grow(base, 5));
        assert_eq!(tx.inner.max_fee_per_gas(), bound, "not M × base");
        self.base_fee(tx.inner.max_fee_per_gas() * 100).await;
        for at in [late - 1, late] {
            let early = r.status(id).await.unwrap().tx_hashes;
            assert_eq!(early, [hash], "cancelled early");
            self.owner.anvil_set_next_block_timestamp(at).await.unwrap();
            self.owner.evm_mine(None).await.unwrap();
            r.tick().await.unwrap();
        }
        assert!(!self.mined(hash).await, "mined above its fee cap");
        (id, request, tx, raw.unwrap())
    }
}

/// Fails `eth_sendRawTransaction` once when armed: `RACE` mines a transaction of the
/// key first, `ECHO` sends the transaction, then answers with a pool's refusal. `LOST`
/// sends it with a transport error on every send, and shows no transaction by hash, as
/// a node whose forward to the sequencer looked failed. `STALL` and
/// `BROKE` make every `eth_call` a node error: a wrong chain id, and no funds.
#[derive(Clone)]
struct Racing(DynProvider, std::sync::Arc<std::sync::atomic::AtomicU8>);

const RACE: u8 = 1;
const ECHO: u8 = 2;
const STALL: u8 = 3;
const BROKE: u8 = 4;
/// Fails `eth_getBalance` at a block hash not required canonical: a receipt's loss reads.
const BLIND: u8 = 5;
/// Answers `eth_getTransactionReceipt` with what does not parse.
const GARBLED: u8 = 6;
/// `BLIND`, and `eth_getTransactionCount` one behind, as from a lagging node.
const LAGGING: u8 = 7;
/// Adds an `l1Fee` of 1 wei to each receipt.
const L1_WEI: u8 = 8;
/// Fails `eth_getTransactionReceipt` with a node error.
const DOWN: u8 = 9;
/// Refuses the next raw transaction unsent, as a pool refuses one over 128 KiB, naming
/// it in camelCase.
const OVERSIZED: u8 = 10;
/// Never answers `eth_getTransactionCount`, as a node that accepts and stalls.
const HANG: u8 = 11;
/// Refuses every raw transaction unsent, as a node whose pool is full.
const FULL: u8 = 12;
const LOST: u8 = 13;
/// Sends the next raw transaction, then never answers.
const SILENT: u8 = 14;
/// Refuses every raw transaction unsent as oversized, each after [`SLOWLY`].
const SLOW: u8 = 15;
/// Refuses the next raw transaction unsent as Nethermind does one that a pending
/// transaction of the key holds its nonce against.
const NOT_ALLOWED: u8 = 16;
/// Answers `eth_simulateV1` of more than one call with an error response.
const CUTS_DOWN: u8 = 17;
/// Answers a receipt with no block, as for a pending transaction.
const PENDING: u8 = 18;
/// Answers no receipt, as after a reorg that took its block back.
const GONE: u8 = 19;
/// Mines a block [`AGES`] later, then refuses the next raw transaction unsent as
/// oversized.
const AGED: u8 = 20;
const AGES: u64 = 20;
/// Mines a block [`AGES`] later before it answers the next receipt.
const ARRIVES: u8 = 21;
/// Fails `eth_getTransactionByHash` with a node error.
const UNSEEN: u8 = 22;

const SLOWLY: Duration = Duration::from_secs(1);

type Boxed<'a, T> =
    alloy::transports::BoxFuture<'a, alloy::transports::TransportResult<T>>;

impl Provider for Racing {
    fn root(&self) -> &alloy::providers::RootProvider {
        self.0.root()
    }

    fn fill_and_sign_transaction<'a, 'b>(
        &'a self,
        tx: TransactionRequest,
    ) -> Boxed<'b, alloy::consensus::TxEnvelope>
    where
        'a: 'b,
    {
        Box::pin(self.0.fill_and_sign_transaction(tx))
    }

    fn call(
        &self,
        tx: TransactionRequest,
    ) -> alloy::providers::EthCall<alloy::network::Ethereum, Bytes> {
        self.0.call(match self.1.load(Ordering::Relaxed) {
            STALL => tx.with_chain_id(1),
            BROKE => tx.from(Address::repeat_byte(2)),
            _ => tx,
        })
    }

    fn simulate<'req>(
        &self,
        payload: &'req alloy::rpc::types::simulate::SimulatePayload,
    ) -> alloy::providers::RpcWithBlock<
        &'req alloy::rpc::types::simulate::SimulatePayload,
        Vec<alloy::rpc::types::simulate::SimulatedBlock<alloy::rpc::types::Block>>,
    > {
        let calls: usize = payload
            .block_state_calls
            .iter()
            .map(|b| b.calls.len())
            .sum();
        if self.1.load(Ordering::Relaxed) == CUTS_DOWN && calls > 1 {
            // A method anvil lacks: its error response.
            return self.0.client().request("eth_simulateV0", payload).into();
        }
        self.0.simulate(payload)
    }

    fn get_balance(
        &self,
        address: Address,
    ) -> alloy::providers::RpcWithBlock<Address, U256, U256> {
        let (inner, mode) = (self.0.clone(), self.1.clone());
        alloy::providers::RpcWithBlock::new_provider(move |block| {
            let receipts =
                matches!(block, BlockId::Hash(h) if h.require_canonical.is_none());
            if [BLIND, LAGGING].contains(&mode.load(Ordering::Relaxed)) && receipts {
                let blind = alloy::transports::TransportErrorKind::custom_str("blind");
                return alloy::providers::ProviderCall::ready(Err(blind));
            }
            let inner = inner.clone();
            let balance = async move { inner.get_balance(address).block_id(block).await };
            alloy::providers::ProviderCall::BoxedFuture(Box::pin(balance))
        })
    }

    fn get_transaction_by_hash(
        &self,
        hash: B256,
    ) -> alloy::providers::ProviderCall<(B256,), Option<Transaction>> {
        match self.1.load(Ordering::Relaxed) {
            LOST => alloy::providers::ProviderCall::ready(Ok(None)),
            UNSEEN => {
                let down = alloy::transports::TransportErrorKind::custom_str("down");
                alloy::providers::ProviderCall::ready(Err(down))
            }
            _ => self.0.get_transaction_by_hash(hash),
        }
    }

    fn get_transaction_count(
        &self,
        address: Address,
    ) -> alloy::providers::RpcWithBlock<
        Address,
        alloy::primitives::U64,
        u64,
        fn(alloy::primitives::U64) -> u64,
    > {
        let (inner, mode) = (self.0.clone(), self.1.clone());
        alloy::providers::RpcWithBlock::new_provider(move |block| {
            if mode.load(Ordering::Relaxed) == HANG {
                let hang = std::future::pending();
                return alloy::providers::ProviderCall::BoxedFuture(Box::pin(hang));
            }
            let (inner, lag) = (inner.clone(), mode.load(Ordering::Relaxed) == LAGGING);
            let count = async move {
                let count = inner.get_transaction_count(address).block_id(block).await?;
                Ok(count - u64::from(lag))
            };
            alloy::providers::ProviderCall::BoxedFuture(Box::pin(count))
        })
    }

    fn raw_request<'a, 'b, P, R>(
        &'a self,
        method: std::borrow::Cow<'static, str>,
        params: P,
    ) -> Boxed<'b, R>
    where
        P: alloy::rpc::json_rpc::RpcSend + 'b,
        R: alloy::rpc::json_rpc::RpcRecv + 'b,
        Self: Sized + 'b,
        'a: 'b,
    {
        Box::pin(async move {
            let (mode, receipt) = (
                self.1.load(Ordering::Relaxed),
                method == "eth_getTransactionReceipt",
            );
            if mode == GARBLED && receipt {
                let e = serde_json::from_str::<u8>("{}").unwrap_err();
                return Err(alloy::transports::RpcError::deser_err(e, "{}"));
            }
            if mode == DOWN && receipt {
                return Err(alloy::transports::TransportErrorKind::custom_str("down"));
            }
            if mode == PENDING && receipt {
                let mut receipt: serde_json::Value =
                    self.0.raw_request(method, params).await?;
                if let Some(fields) = receipt.as_object_mut() {
                    fields.insert("blockHash".into(), serde_json::Value::Null);
                    fields.insert("blockNumber".into(), serde_json::Value::Null);
                }
                return Ok(serde_json::from_value(receipt).unwrap());
            }
            if mode == ARRIVES && receipt {
                self.1.store(0, Ordering::Relaxed);
                let latest = self.0.get_block_by_number(Default::default()).await?;
                let at = latest.unwrap().header.timestamp + AGES;
                self.0.anvil_set_next_block_timestamp(at).await?;
                self.0.evm_mine(None).await?;
            }
            if mode == GONE && receipt {
                return Ok(serde_json::from_value(serde_json::Value::Null).unwrap());
            }
            if mode == L1_WEI && receipt {
                let mut receipt: serde_json::Value =
                    self.0.raw_request(method, params).await?;
                if let Some(fields) = receipt.as_object_mut() {
                    fields.insert("l1Fee".into(), "0x1".into());
                }
                return Ok(serde_json::from_value(receipt).unwrap());
            }
            self.0.raw_request(method, params).await
        })
    }

    fn send_raw_transaction<'a, 'b, 'c>(
        &'a self,
        raw: &'b [u8],
    ) -> Boxed<'c, alloy::providers::PendingTransactionBuilder<alloy::network::Ethereum>>
    where
        'a: 'c,
        'b: 'c,
    {
        Box::pin(async move {
            let mode = self.1.swap(0, Ordering::Relaxed);
            if mode == FULL {
                self.1.store(FULL, Ordering::Relaxed);
                let full = r#"{"code": -32000, "message": "txpool is full"}"#;
                let full = serde_json::from_str(full).unwrap();
                return Err(alloy::transports::RpcError::ErrorResp(full));
            }
            if mode == RACE {
                let any = TransactionRequest::default().with_to(Address::repeat_byte(1));
                let sent = self.0.send_transaction(any).await?;
                sent.get_receipt().await.unwrap();
            }
            if mode == SLOW {
                self.1.store(SLOW, Ordering::Relaxed);
                tokio::time::sleep(SLOWLY).await;
            }
            if mode == AGED {
                let latest = self.0.get_block_by_number(Default::default()).await?;
                let at = latest.unwrap().header.timestamp + AGES;
                self.0.anvil_set_next_block_timestamp(at).await?;
                self.0.evm_mine(None).await?;
            }
            if mode == NOT_ALLOWED {
                let refused = r#"{"code": -32010, "message": "ReplacementNotAllowed"}"#;
                let refused = serde_json::from_str(refused).unwrap();
                return Err(alloy::transports::RpcError::ErrorResp(refused));
            }
            if [OVERSIZED, SLOW, AGED].contains(&mode) {
                let refused = r#"{"code": -32000, "message": "OversizedData"}"#;
                let refused = serde_json::from_str(refused).unwrap();
                return Err(alloy::transports::RpcError::ErrorResp(refused));
            }
            if mode == LOST {
                self.1.store(LOST, Ordering::Relaxed);
            }
            let sent = self.0.send_raw_transaction(raw).await?;
            if mode == SILENT {
                std::future::pending::<()>().await;
            }
            if mode == LOST {
                let lost = "error sending request: connection reset";
                return Err(alloy::transports::TransportErrorKind::custom_str(lost));
            }
            if mode != ECHO {
                return Ok(sent);
            }
            let echoed = r#"{"code": -32000, "message": "transaction underpriced"}"#;
            let echoed = serde_json::from_str(echoed).unwrap();
            Err(alloy::transports::RpcError::ErrorResp(echoed))
        })
    }
}

/// Sets the identity's debt in the ledger at `.1` as a run is simulated: after a check
/// reads its terms, before it queues. Signs with the wrapped provider's wallet.
struct Indebting(DynProvider, PathBuf, (B256, B256), U256);

impl Provider for Indebting {
    fn root(&self) -> &alloy::providers::RootProvider {
        self.0.root()
    }

    fn fill_and_sign_transaction<'a, 'b>(
        &'a self,
        tx: TransactionRequest,
    ) -> Boxed<'b, alloy::consensus::TxEnvelope>
    where
        'a: 'b,
    {
        Box::pin(self.0.fill_and_sign_transaction(tx))
    }

    fn simulate<'req>(
        &self,
        payload: &'req alloy::rpc::types::simulate::SimulatePayload,
    ) -> alloy::providers::RpcWithBlock<
        &'req alloy::rpc::types::simulate::SimulatePayload,
        Vec<alloy::rpc::types::simulate::SimulatedBlock<alloy::rpc::types::Block>>,
    > {
        owe(&self.1, self.2, self.3);
        self.0.simulate(payload)
    }
}

/// A debt raised between a batch's check and its queueing refuses it, a sign-in too:
/// it repays only the debt it was checked with.
#[tokio::test]
async fn a_debt_raised_after_the_check_refuses_the_batch() {
    let o = Onboarding::new(true).await;
    let (path, debt) = (db("raised"), U256::ONE);
    let indebting = Indebting(o.relayer.clone(), path.clone(), o.identity(), debt);
    let r = Relayer::start(indebting, o.config(), &path).await.unwrap();
    let refused = r.relay(&o.request_for(&o.onboarding()).await).await;
    let owed = matches!(refused, Err(Refusal::DebtOwed { debt: d }) if d == debt);
    assert!(owed, "{refused:?}");
}

/// A debt cleared between a batch's check and its queueing is not the batch's to
/// repay: reverting, it fails no repay.
#[tokio::test]
async fn a_debt_cleared_after_the_check_is_not_repaid() {
    let o = Onboarding::new(true).await;
    let path = db("cleared");
    let clearing = Indebting(o.relayer.clone(), path.clone(), o.identity(), U256::ZERO);
    let r = Relayer::start(clearing, o.config(), &path).await.unwrap();
    owe(&path, o.identity(), U256::from(LINK_FEE));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
    let reverted = |s: &Status| matches!(s, Status::Included { reverted: true, .. });
    o.settle(&r, id, reverted).await;
    assert_eq!(
        failed_repays(&path),
        0,
        "a repay of a debt cleared before it"
    );
}

/// One id and one transaction for a request delivered twice, across a restart
/// too; another batch of the busy identity is refused; its paid row is dropped
/// `receipt_lag_blocks` after its receipt; a foreign nonce refuses start after that.
#[tokio::test]
async fn the_same_request_twice_is_one_id_and_one_transaction() {
    let o = Onboarding::new(true).await;
    let (db, request) = (db("same"), o.request_for(&o.onboarding()).await);
    let r = o.start(&db).await.unwrap();
    let id = r.relay(&request).await.unwrap();
    assert_eq!(r.relay(&request).await.unwrap(), id, "a second id");
    let busy = o.onboard(&r, o.longest() - 1).await;
    let busy = matches!(busy, Err(Refusal::IdentityBusy { id: first }) if first == id);
    assert!(busy, "another batch for a busy identity");
    let report = o.settle(&r, id, included).await;
    o.assert_within_refund(&report.tx_hashes, U256::ZERO).await;
    drop(r);
    let r = o.restart(&db).await.unwrap(); // latest = stored next, with our receipt
    let again = r.relay(&request).await.unwrap();
    assert_eq!(again, id, "a new id after restart");
    r.tick().await.unwrap();
    assert_eq!(r.status(id).await.unwrap().tx_hashes, report.tx_hashes);
    assert_eq!(o.relayer_nonce().await, 1, "sent twice");
    let Status::Included { block, .. } = report.status else {
        panic!()
    };
    let head = o.owner.get_block_number().await.unwrap();
    let lag = block + o.config().receipt_lag_blocks - head;
    o.owner.anvil_mine(Some(lag - 1), None).await.unwrap();
    r.tick().await.unwrap();
    assert!(r.status(id).await.is_ok(), "dropped before its lag");
    o.owner.anvil_mine(Some(1), None).await.unwrap();
    r.tick().await.unwrap();
    let gone = r.status(id).await.expect_err("kept past its lag");
    assert!(matches!(gone.downcast_ref(), Some(Stop::Unknown)), "{gone}");
    drop(r);
    o.foreign().await;
    let refused = o.restart(&db).await.err().unwrap();
    assert!(refused.contains("inspect the key's nonce"), "{refused}");
}

/// An instance holds `flock` on `<db>.lock`; any other holder refuses start. A
/// database of another schema version is refused, naming the fix, by start and by
/// `stats`, and so are settings under the least the sender keeps.
#[tokio::test]
async fn a_second_instance_or_an_older_schema_is_refused() {
    let (o, db) = (Onboarding::new(false).await, db("lock"));
    let lock = format!("{}.lock", db.display());
    let r = o.start(&db).await.unwrap();
    let refused = o.start(&db).await.err().unwrap();
    assert!(refused.contains(&lock), "{refused}");
    let held = std::fs::File::open(&lock).unwrap();
    assert!(held.try_lock().is_err(), "no flock on {lock}");
    drop(r);
    // A child spawned meanwhile may hold the lock until its exec.
    for _ in 0..20 {
        if held.try_lock().is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    held.try_lock().unwrap();
    assert!(o.start(&db).await.err().unwrap().contains(&lock));
    let old = crate::db("schema");
    let conn = rusqlite::Connection::open(&old).unwrap();
    conn.execute_batch("CREATE TABLE nonce (next); PRAGMA user_version = 11")
        .unwrap();
    let refused = o.start(&old).await.err().unwrap();
    assert!(refused.contains("fresh database file"), "{refused}");
    let short = Config {
        inclusion_window: o.config().block_time,
        ..o.config()
    };
    let cheap = Config {
        max_cancel_fee_percent: o.config().max_fee_percent,
        ..o.config()
    };
    let none = Config {
        supported_releases: vec![],
        ..o.config()
    };
    let mainnet = Config {
        chain_id: 1,
        ..o.config()
    };
    let heavy = Config {
        session_gas_limit: 2_000_001,
        ..o.config()
    };
    let instant = Config {
        block_time: std::time::Duration::ZERO,
        ..o.config()
    };
    for (config, setting) in [
        (short, "inclusion_window"),
        (cheap, "max_cancel_fee_percent"),
        (none, "supported_releases"),
        (mainnet, "sponsor_onboarding"),
        (heavy, "session_gas_limit 2000001 is over per_node_gas's"),
        (instant, "block_time is 0"),
    ] {
        let refused = Relayer::start(o.relayer.clone(), config, &crate::db("bad")).await;
        let refused = refused.err().unwrap().to_string();
        assert!(refused.contains(setting), "{refused}");
    }
    let least = Config {
        inclusion_window: 2 * o.config().block_time,
        max_fee_percent: 100,
        max_cancel_fee_percent: 110,
        ..o.config()
    };
    Relayer::start(o.relayer.clone(), least, &crate::db("least"))
        .await
        .unwrap();
    // `stats` refuses a ledger of another schema version too.
    let ledger = rusqlite::Connection::open(&db).unwrap();
    ledger.pragma_update(None, "user_version", 5).unwrap();
    let refused = relayer::stats::stats(&db).err().unwrap();
    assert!(
        refused.to_string().contains("schema version 5"),
        "{refused}"
    );
}

/// A send left pending at a restart holds the queue: past its inclusion window, its
/// stored raw transaction is sent again, not cancelled, once, and another identity's
/// batch waits until it lands.
#[tokio::test]
async fn a_send_pending_at_start_lands_once_before_the_next() {
    let (mut o, db) = (Onboarding::new(true).await, db("crash"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&db).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    r.tick().await.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    o.owner.anvil_drop_transaction(hashes[0]).await.unwrap();
    drop(r);
    let r = o.restart(&db).await.unwrap();
    o.other_identity(1).await;
    let next = o.queue(&r).await;
    let late = o.now().await + o.config().inclusion_window.as_secs();
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap();
    let pending = o.owner.get_transaction_by_hash(hashes[0]).await.unwrap();
    assert!(pending.is_some(), "not sent again");
    let held = r.status(next).await.unwrap().status;
    assert!(matches!(held, Status::Queued), "served first: {held:?}");
    let report = o.settle(&r, id, included).await;
    assert_eq!(report.tx_hashes, hashes, "not the stored raw transaction");
    assert!(o.receipt(hashes[0]).await.status(), "reverted");
}

/// Two wallets of one identity, at two salts: the second's batch is busy while the
/// first is queued, and fails its check once the first landed. The relayer gains the
/// first's refund net of its value and gas, and pays nothing for the second.
#[tokio::test]
async fn one_identity_is_sent_one_batch_at_a_time() {
    let mut o = Onboarding::new(true).await;
    let r = o.start(&db("collide")).await.unwrap();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let first = o.queue(&r).await;
    o.wallet_at(U256::ONE).await;
    let second = o.request_for(&o.onboarding()).await;
    let busy = r.relay(&second).await;
    let busy = matches!(busy, Err(Refusal::IdentityBusy { id }) if id == first);
    assert!(busy, "queued beside the first");
    r.tick().await.unwrap();
    assert!(matches!(
        r.status(first).await.unwrap().status,
        Status::Sent
    ));
    let busy = r.relay(&second).await;
    assert!(
        matches!(&busy, Err(Refusal::IdentityBusy { id }) if *id == first),
        "{busy:?}"
    );
    assert!(r.status(first).await.is_ok(), "the sent row was replaced");
    let before = o.owner.get_balance(o.relayer_address).await.unwrap();
    let hash = o.settle(&r, first, included).await.tx_hashes[0];
    let refused = r.relay(&second).await;
    assert!(
        matches!(refused, Err(Refusal::Reverted { .. })),
        "{refused:?}"
    );
    let receipt = o.receipt(hash).await;
    let gas = gas_cost(&receipt);
    let after = o.owner.get_balance(o.relayer_address).await.unwrap();
    assert_eq!(after, before + o.refund() - o.value - gas);
}

/// A batch for a queued identity's wallet that its key did not sign fails its check,
/// and learns nothing of the queued request; the owner's second batch is busy with the
/// first's id.
#[tokio::test]
async fn a_stranger_learns_nothing_of_a_queued_batch() {
    let mut o = Onboarding::new(true).await;
    let r = o.start(&db("stranger")).await.unwrap();
    let first = o.queue(&r).await;
    let owner = std::mem::replace(&mut o.k, PrivateKeySigner::random());
    let stranger = r.relay(&o.request_for(&o.onboarding()).await).await;
    let refused = matches!(stranger, Err(Refusal::Reverted { .. }));
    assert!(refused, "{stranger:?}");
    o.k = owner;
    let again = o.onboard(&r, o.longest() - 1).await;
    let busy = matches!(again, Err(Refusal::IdentityBusy { id }) if id == first);
    assert!(busy, "{again:?}");
}

/// A send priced out by the base fee is replaced when its window ends, long before its
/// deadline, by a 0-value self-send at its nonce, +10% on both fees and its cap at least
/// twice the base fee. Lost by the node with the base fee below its cap, that cancel is
/// sent again; above it, a new one is signed. `cancelled`, its id is not queued again,
/// its cost is the relayer's, not its identity's debt, and its row is busy until
/// `receipt_lag_blocks` pass; then the next onboarding repays the debt. A cancel of a
/// repay is not a failed repay, and repays nothing.
#[tokio::test]
async fn a_send_priced_out_is_cancelled_when_its_window_ends() {
    let (o, path) = (Onboarding::new(true).await, db("cancel"));
    let r = o.start(&path).await.unwrap();
    let owed = U256::from(1_000_000_000u64);
    owe(&path, o.identity(), owed);
    let m = o.config().max_fee_percent.into();
    let (id, request, sent, _) = o.priced_out(&r, m).await;
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let base = latest.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    let cancel = o.tx(hashes[1]).await;
    for _ in 0..3 {
        o.owner.anvil_drop_transaction(hashes[1]).await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
        r.tick().await.unwrap();
    }
    assert_eq!(
        r.status(id).await.unwrap().tx_hashes,
        hashes,
        "raised below its cap"
    );
    let again = o.owner.get_transaction_by_hash(hashes[1]).await.unwrap();
    assert!(again.is_some(), "not sent again");
    let (c, s) = (&cancel.inner, &sent.inner);
    o.base_fee(2 * c.max_fee_per_gas()).await;
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap();
    o.base_fee(1_000_000_000).await;
    o.owner.evm_mine(None).await.unwrap();
    let cancelled = |s: &Status| matches!(s, Status::Cancelled { .. });
    let report = o.settle(&r, id, cancelled).await;
    assert_eq!(report.tx_hashes[..2], hashes);
    let raised = o.tx(report.tx_hashes[2]).await;
    let to_self = (Some(o.relayer_address), U256::ZERO, s.nonce());
    assert_eq!((c.to(), c.value(), c.nonce()), to_self);
    assert!(c.max_fee_per_gas() * 10 >= s.max_fee_per_gas() * 11);
    assert!(
        c.max_fee_per_gas() >= 2 * u128::from(base),
        "below 2 × base"
    );
    let tip = |t: &Transaction| t.inner.max_priority_fee_per_gas().unwrap();
    assert!(tip(&cancel) * 10 >= tip(&sent) * 11);
    let twice = 4 * c.max_fee_per_gas(); // twice the base fee it was raised at
    assert_eq!(raised.inner.max_fee_per_gas(), twice, "not 2 × base");
    assert!(tip(&raised) * 10 >= tip(&cancel) * 11);
    let landed = o.receipt(report.tx_hashes[2]).await;
    let cost = U256::from(landed.gas_used) * U256::from(landed.effective_gas_price);
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid),
        (owed, cost, U256::ZERO),
        "not the relayer's"
    );
    assert_eq!(
        failed_repays(&path),
        0,
        "a cancelled repay counted as failed"
    );
    let retry = o.onboard(&r, o.longest() - 1).await;
    let busy = matches!(retry, Err(Refusal::IdentityBusy { id: busy }) if busy == id);
    assert!(busy, "{retry:?}");
    drop(r);
    let r = o.restart(&path).await.unwrap();
    assert_eq!(r.relay(&request).await.unwrap(), id);
    let again = r.status(id).await.unwrap();
    let kept = cancelled(&again.status) && again.tx_hashes == report.tx_hashes;
    assert!(kept, "queued again: {:?}", again.status);
    let lag = o.config().receipt_lag_blocks;
    o.owner.anvil_mine(Some(lag), None).await.unwrap();
    r.tick().await.unwrap();
    let retry = o.onboard(&r, o.longest() - 1).await;
    assert!(retry.is_ok(), "a cancelled repay failed: {retry:?}");
}

/// A send the node lost that no longer runs is cancelled at once, inside its window,
/// at 1.1× its cap even when the base fee fell below a tenth of it.
#[tokio::test]
async fn a_lost_send_that_no_longer_runs_is_cancelled_at_once() {
    let o = Onboarding::new(true).await;
    let r = o.start(&db("lost")).await.unwrap();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let sent = r.status(id).await.unwrap().tx_hashes[0];
    let cap = o.tx(sent).await.inner.max_fee_per_gas();
    o.owner.anvil_drop_transaction(sent).await.unwrap();
    o.set_code(o.stack.factory, "5f5ffd").await; // the factory now reverts
    o.base_fee(cap / 1000).await; // 1.1× the send's cap is above the max cancel fee
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    assert_eq!(hashes.len(), 2, "not cancelled at once");
    let cancel = o.tx(hashes[1]).await.inner.max_fee_per_gas();
    assert_eq!(cancel, (cap * 11).div_ceil(10), "not 1.1× the send's cap");
    o.settle(&r, id, |s| matches!(s, Status::Cancelled)).await;
}

/// What the relayers of all this file's tests log, once one installs it.
#[derive(Clone, Default)]
struct Logged(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(line)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A cancel is logged once, however many ticks it takes to land and though it is signed
/// again at a higher fee, with its request's id, the hash it replaces and why: its window
/// ended, or its send no longer runs. So is one whose tick failed once it was stored.
#[tokio::test]
async fn a_cancel_is_logged_once_with_its_reason() {
    let logged = Logged::default();
    let writer = logged.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone());
    tracing::subscriber::set_global_default(subscriber.finish()).unwrap();
    for (reverts, unseen) in [(false, false), (true, false), (false, true)] {
        let o = Onboarding::new(true).await;
        let (r, mode) = o.armable(&db("cancel-logged")).await;
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        let id = o.queue(&r).await;
        r.tick().await.unwrap();
        let sent = r.status(id).await.unwrap().tx_hashes[0];
        o.owner.anvil_drop_transaction(sent).await.unwrap();
        let late = o.now().await + o.config().inclusion_window.as_secs();
        let (at, why) = match reverts {
            true => {
                o.set_code(o.stack.factory, "5f5ffd").await;
                (late - 1, "Reverted".to_owned())
            }
            false => (late, format!("not mined by {late}")),
        };
        o.owner.anvil_set_next_block_timestamp(at).await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
        if unseen {
            mode.store(UNSEEN, Ordering::Relaxed);
            r.tick().await.expect_err("the cancel was looked up");
            assert_eq!(r.status(id).await.unwrap().tx_hashes.len(), 2, "not stored");
            mode.store(0, Ordering::Relaxed);
        }
        r.tick().await.unwrap();
        let cancel = o.tx(r.status(id).await.unwrap().tx_hashes[1]).await;
        o.base_fee(cancel.inner.max_fee_per_gas() + 1).await;
        o.owner.evm_mine(None).await.unwrap();
        for _ in 0..2 {
            r.tick().await.unwrap();
        }
        assert_eq!(r.status(id).await.unwrap().tx_hashes.len(), 3, "not again");
        let text = String::from_utf8(logged.0.lock().unwrap().clone()).unwrap();
        let this = format!("cancelling {id}");
        let cancels: Vec<_> = text.lines().filter(|l| l.contains(&this)).collect();
        let [line] = cancels[..] else {
            panic!("{cancels:?}")
        };
        for part in [format!("sent as {sent}"), why] {
            assert!(line.contains(&part), "no {part}: {line}");
        }
        o.settle(&r, id, |s| matches!(s, Status::Cancelled)).await;
    }
}

/// A lost send whose run the node refuses for good, as with no funds, is cancelled at
/// once, not held as each tick's error until its window ends.
#[tokio::test]
async fn a_lost_send_whose_run_the_node_refuses_for_good_is_cancelled_at_once() {
    let o = Onboarding::new(true).await;
    let (r, mode) = o.armable(&db("lost-broke")).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let sent = r.status(id).await.unwrap().tx_hashes[0];
    o.owner.anvil_drop_transaction(sent).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    mode.store(BROKE, Ordering::Relaxed);
    r.tick().await.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    assert_eq!(hashes.len(), 2, "not cancelled at once");
}

/// A landed cancel whose balances are unread is pending, then charged once they read.
#[tokio::test]
async fn a_cancel_is_pending_until_its_balances_are_read() {
    let (o, path) = (Onboarding::new(true).await, db("blind-cancel"));
    let (r, mode) = o.armable(&path).await;
    let pending = || relayer::stats::stats(&path).unwrap().pending;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let sent = r.status(id).await.unwrap().tx_hashes[0];
    o.owner.anvil_drop_transaction(sent).await.unwrap();
    o.set_code(o.stack.factory, "5f5ffd").await; // the factory now reverts
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap(); // its cancel, broadcast unarmed
    mode.store(BLIND, Ordering::Relaxed);
    let report = o.settle(&r, id, |s| matches!(s, Status::Cancelled)).await;
    r.tick().await.unwrap();
    assert_eq!(pending(), 1, "charged before read");
    mode.store(0, Ordering::Relaxed);
    r.tick().await.unwrap();
    assert_eq!(pending(), 0, "uncharged");
    let cancel = gas_cost(&o.receipt(report.tx_hashes[1]).await);
    assert_eq!(relayer::stats::stats(&path).unwrap().spent, cancel);
}

/// A landed cancel whose balances stay unread past `receipt_lag_blocks` is the
/// relayer's: the debt its row was admitted to repay stays, and it is no failed repay.
#[tokio::test]
async fn a_cancel_unread_past_the_lag_keeps_its_debt() {
    let (o, path) = (Onboarding::new(true).await, db("blind-cancel-lag"));
    let (r, mode) = o.armable(&path).await;
    let owed = U256::from(1_000_000_000u64);
    owe(&path, o.identity(), owed);
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let sent = r.status(id).await.unwrap().tx_hashes[0];
    o.owner.anvil_drop_transaction(sent).await.unwrap();
    o.set_code(o.stack.factory, "5f5ffd").await; // the factory now reverts
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap(); // its cancel
    mode.store(BLIND, Ordering::Relaxed);
    let report = o.settle(&r, id, |s| matches!(s, Status::Cancelled)).await;
    let lag = o.config().receipt_lag_blocks;
    o.owner.anvil_mine(Some(lag), None).await.unwrap();
    r.tick().await.unwrap();
    mode.store(0, Ordering::Relaxed);
    let cancel = gas_cost(&o.receipt(report.tx_hashes[1]).await);
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid, stats.pending),
        (owed, cancel, U256::ZERO, 0),
        "not borne"
    );
    assert_eq!(
        failed_repays(&path),
        0,
        "a cancel counted as a failed repay"
    );
}

/// The original wins the nonce over its cancel: resolved from its receipt, no pause.
#[tokio::test]
async fn the_original_landing_before_its_cancel_resolves_from_its_receipt() {
    let o = Onboarding::new(true).await;
    let r = o.start(&db("race")).await.unwrap();
    let m = o.config().max_fee_percent.into();
    let (id, _, sent, raw) = o.priced_out(&r, m).await;
    r.tick().await.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    assert_eq!(hashes.len(), 2, "no cancel at the window's end");
    o.owner.anvil_drop_transaction(hashes[1]).await.unwrap();
    o.base_fee(sent.inner.max_fee_per_gas() / 2).await;
    o.owner.evm_mine(None).await.unwrap();
    let _pending = o.owner.send_raw_transaction(&raw).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    assert!(o.mined(*sent.inner.tx_hash()).await);
    o.settle(&r, id, included).await;
    assert!(!r.paused(), "an alarm on our own receipt");
}

/// A foreign nonce pauses sending, and requests are refused `Paused`; our stored nonce
/// under it refuses start.
#[tokio::test]
async fn a_foreign_nonce_at_runtime_pauses_sending() {
    let (mut o, db) = (Onboarding::new(true).await, db("pause"));
    let r = o.start(&db).await.unwrap();
    o.foreign().await;
    o.onboard(&r, o.longest()).await.unwrap();
    let _ = r.tick().await;
    assert!(r.paused(), "no pause on a foreign nonce");
    o.wallet_at(U256::ONE).await;
    let refused = o.onboard(&r, o.longest()).await;
    assert!(matches!(refused, Err(Refusal::Paused)), "{refused:?}");
    let _ = r.tick().await;
    assert_eq!(o.relayer_nonce().await, 1, "sent while paused");
    drop(r);
    let refused = o.restart(&db).await.err().unwrap();
    assert!(refused.contains("inspect the key's nonce"), "{refused}");
}

/// A foreign transaction mined at a stored send's nonce after its window pauses sending
/// once our receipt is still missing `receipt_lag_blocks` later, with no cancel signed,
/// and stays paused, another identity's batch held; the stored send without a receipt
/// refuses start.
#[tokio::test]
async fn a_foreign_transaction_at_a_stored_nonce_pauses_sending() {
    let (mut o, db) = (Onboarding::new(true).await, db("taken"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&db).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    r.tick().await.unwrap();
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    o.other_identity(1).await;
    let next = o.queue(&r).await;
    o.owner.anvil_drop_transaction(hash).await.unwrap();
    let late = o.now().await + o.config().inclusion_window.as_secs();
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    o.foreign().await;
    for lag in 0..=o.config().receipt_lag_blocks {
        assert!(!r.paused(), "paused {lag} blocks after a missing receipt");
        r.tick().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
    }
    r.tick().await.unwrap();
    assert!(r.paused(), "no pause on a taken nonce");
    assert_eq!(r.status(id).await.unwrap().tx_hashes, [hash], "cancelled");
    let held = r.status(next).await.unwrap().status;
    assert!(matches!(held, Status::Queued), "sent past it: {held:?}");
    drop(r);
    let refused = o.restart(&db).await.err().unwrap();
    assert!(refused.contains("inspect the key's nonce"), "{refused}");
}

/// A landed send left uncharged whose receipt a reorg takes back, its nonce still
/// mined, is in flight again: it pauses sending `receipt_lag_blocks` later.
#[tokio::test]
async fn an_uncharged_send_whose_receipt_vanishes_pauses_sending() {
    let (o, path) = (Onboarding::new(true).await, db("gone"));
    let (r, mode) = o.armable(&path).await;
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    mode.store(BLIND, Ordering::Relaxed);
    o.settle(&r, id, |s| matches!(s, Status::Included { .. }))
        .await;
    assert_eq!(relayer::stats::stats(&path).unwrap().pending, 1, "charged");
    mode.store(GONE, Ordering::Relaxed);
    for lag in 0..=o.config().receipt_lag_blocks {
        assert!(!r.paused(), "paused {lag} blocks after a missing receipt");
        r.tick().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
    }
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    assert!(r.paused(), "no pause on a vanished receipt: {status:?}");
    assert!(matches!(status, Status::Sent), "{status:?}");
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    mode.store(0, Ordering::Relaxed); // the receipt served again: charged, then pruned
    r.tick().await.unwrap();
    assert!(!r.paused(), "paused with its receipt back");
    let spent = relayer::stats::stats(&path).unwrap().spent;
    assert_eq!(spent, gas_cost(&o.receipt(hash).await), "uncharged");
}

/// On an OP-stack chain a rise of the oracle's bound since the check that the refund
/// no longer covers fails a send for `value + limit × floor + k × U`; one it covers
/// sends. A balance below a send's worst cost fails it unpaused, and one of exactly
/// `gasLimit × maxFeePerGas + k × U + value` sends, within the refund's L1 part, and
/// is the relayer's charge when its receipt does not parse, which clears the debt it
/// repays. A debt that leaves the refund just its check's price lowers the cap by the
/// bound's rise.
#[tokio::test]
async fn a_balance_of_the_worst_cost_sends_on_an_op_stack_chain() {
    let o = Onboarding::new(true).await;
    let mut config = o.config();
    config.l1_fee = L1Fee::OpStack;
    // M well over the floor, so the cover sets the cap.
    (config.max_fee_percent, config.max_cancel_fee_percent) = (1000, 2000);
    // An oracle whose `getL1FeeUpperBound` is `wei`.
    let oracle = async |wei: u128| {
        o.set_code(ORACLE, &format!("7f{wei:064x}5f5260205ff3"))
            .await
    };
    let gwei = 1_000_000_000u128;
    // `k × U` a gwei under `R - value`: a cap far below the floor.
    let short = (u128::try_from(o.refund() - o.value).unwrap() - gwei) * 10 / 13;
    oracle(10 * gwei).await;
    let k_u = U256::from(13 * gwei);
    let mode = std::sync::Arc::new(AtomicU8::new(0));
    let racing = Racing(o.relayer.clone(), mode.clone());
    let path = db("l1");
    let r = Relayer::start(racing, config, &path).await;
    let (r, request) = (r.unwrap(), o.request_for(&o.onboarding()).await);
    let id = r.relay(&request).await.unwrap();
    oracle(short).await;
    let pinned = o.owner.get_block_by_number(Default::default()).await;
    let base = u128::from(pinned.unwrap().unwrap().header.base_fee_per_gas.unwrap());
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    let Status::Failed(Refusal::RefundTooLow { refund, required }) = status else {
        panic!("{status:?}")
    };
    assert_eq!(refund, o.refund());
    oracle(10 * gwei).await;
    // The debt that leaves `R - value` exactly the check's price.
    let (net, identity) = (o.refund() - o.value, o.identity());
    owe(&path, identity, net);
    let priced = r.relay(&request).await;
    let Err(Refusal::RefundTooLow { required: due, .. }) = priced else {
        panic!("{priced:?}")
    };
    let owed = net - (due - o.value - net);
    owe(&path, identity, owed);
    assert_eq!(r.relay(&request).await.unwrap(), id);
    oracle(20 * gwei).await;
    o.set_balance(o.relayer_address, U256::from(1)).await;
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    let Status::Failed(Refusal::RelayerUnderfunded {
        required: worst, ..
    }) = status
    else {
        panic!("{status:?}")
    };
    assert!(!r.paused(), "paused by one request");
    // A wei short of the cost and the value, though well over the cost.
    o.set_balance(o.relayer_address, worst - U256::ONE).await;
    oracle(10 * gwei).await;
    assert_eq!(r.relay(&request).await.unwrap(), id);
    oracle(20 * gwei).await;
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    let refused = matches!(status, Status::Failed(Refusal::RelayerUnderfunded { .. }));
    assert!(refused, "{status:?}");
    o.set_balance(o.relayer_address, worst).await;
    oracle(10 * gwei).await;
    assert_eq!(r.relay(&request).await.unwrap(), id);
    oracle(20 * gwei).await;
    r.tick().await.unwrap();
    o.owner.evm_mine(None).await.unwrap(); // the send mined
    mode.store(GARBLED, Ordering::Relaxed);
    for _ in 1..o.config().node_error_ticks {
        r.tick().await.expect_err("no parse error");
    }
    r.tick().await.unwrap();
    let hashes = r.status(id).await.unwrap().tx_hashes;
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats.spent, stats.debt),
        (worst - o.value, U256::ZERO),
        "not the send's worst without its value"
    );
    o.assert_within_refund(&hashes, k_u * U256::from(2)).await;
    let t = o.tx(hashes[0]).await.inner;
    let covered = (net - owed - k_u * U256::from(2)) / U256::from(t.gas_limit());
    assert!(
        U256::from(t.max_fee_per_gas()) <= covered,
        "the cap {} is over what the debt leaves, {covered}",
        t.max_fee_per_gas()
    );
    let cap = U256::from(t.gas_limit()) * U256::from(t.max_fee_per_gas());
    assert_eq!(worst, cap + k_u * U256::from(2) + o.value);
    let floor = U256::from(relayer::config::Eip1559::L1.grow(base, 5));
    let l1 = U256::from(short * 13 / 10);
    assert_eq!(required, o.value + U256::from(t.gas_limit()) * floor + l1);
}

/// On an OP-stack chain an operator fee turned on pauses sending, the request held,
/// until a tick finds it off.
#[tokio::test]
async fn an_operator_fee_pauses_sending_until_it_is_off() {
    let o = Onboarding::new(true).await;
    let config = Config {
        l1_fee: L1Fee::OpStack,
        ..o.config()
    };
    let l1_block =
        alloy::primitives::address!("4200000000000000000000000000000000000015");
    o.set_code(ORACLE, "60206000f3").await; // an L1 bound of 0
    let r = Relayer::start(o.relayer.clone(), config, &db("operator"))
        .await
        .unwrap();
    let id = o.queue(&r).await;
    o.set_code(l1_block, "600160005260206000f3").await; // scalar and constant 1
    let e = r.tick().await.expect_err("sent with the operator fee on");
    assert!(e.to_string().contains("operator fee") && r.paused(), "{e}");
    assert!(r.status(id).await.unwrap().tx_hashes.is_empty(), "sent");
    o.set_code(l1_block, "60206000f3").await;
    o.settle(&r, id, included).await;
    assert!(!r.paused(), "paused with the fee off");
}

/// A receipt with no block, as for a pending transaction, is not charged: its send
/// stays in flight until a receipt in a block is read.
#[tokio::test]
async fn a_receipt_with_no_block_is_not_charged() {
    let o = Onboarding::new(true).await;
    let (r, mode) = o.armable(&db("no-block")).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap(); // sent
    o.owner.evm_mine(None).await.unwrap();
    mode.store(PENDING, Ordering::Relaxed);
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    assert!(
        matches!(status, Status::Sent),
        "charged at no block: {status:?}"
    );
    mode.store(0, Ordering::Relaxed);
    o.settle(&r, id, included).await;
}

/// What start cannot open is named: the ledger's lock, in a directory that does not
/// exist, and the ledger, where a directory stands.
#[tokio::test]
async fn a_ledger_start_cannot_open_is_named() {
    let o = Onboarding::new(true).await;
    let missing = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no-such-dir/x.db");
    let dir = db("a-directory");
    std::fs::create_dir_all(&dir).unwrap();
    let lock = format!("{}.lock", missing.display());
    for (db, named) in [(&missing, lock), (&dir, dir.display().to_string())] {
        let started = Relayer::start(o.relayer.clone(), o.config(), db).await;
        let e = started.err().expect("started without a ledger").to_string();
        assert!(e.starts_with(&format!("{named} cannot be opened")), "{e}");
    }
}

/// At a base fee of 0, a queued request whose cover no longer pays the L1 bound read at
/// its send fails `RefundTooLow`, and the queue moves on.
#[tokio::test]
async fn a_cover_under_the_l1_bound_fails_at_a_zero_base_fee() {
    let o = Onboarding::new(true).await;
    let config = Config {
        l1_fee: L1Fee::OpStack,
        ..o.config()
    };
    // An oracle whose `getL1FeeUpperBound` is `wei`.
    let oracle = async |wei: U256| {
        o.set_code(ORACLE, &format!("7f{wei:064x}5f5260205ff3"))
            .await
    };
    oracle(U256::ZERO).await;
    o.owner
        .anvil_set_next_block_base_fee_per_gas(0)
        .await
        .unwrap();
    o.owner.evm_mine(None).await.unwrap();
    let r = Relayer::start(o.relayer.clone(), config, &db("zero-base"))
        .await
        .unwrap();
    let id = o.queue(&r).await;
    oracle(o.refund()).await;
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    let failed = matches!(status, Status::Failed(Refusal::RefundTooLow { .. }));
    assert!(failed, "{status:?}");
}

/// With M under the fee rule's growth over the window, a request sends at the floor.
#[tokio::test]
async fn a_max_fee_percent_under_the_window_growth_still_sends() {
    let o = Onboarding::new(true).await;
    let config = Config {
        max_fee_percent: 100,
        ..o.config()
    };
    let r = Relayer::start(o.relayer.clone(), config, &db("low-m")).await;
    let (r, latest) = (r.unwrap(), o.owner.get_block_by_number(Default::default()));
    let base = u128::from(
        latest
            .await
            .unwrap()
            .unwrap()
            .header
            .base_fee_per_gas
            .unwrap(),
    );
    let id = o.queue(&r).await;
    let hash = o.settle(&r, id, included).await.tx_hashes[0];
    let floor = relayer::config::Eip1559::L1.grow(base, 5);
    assert_eq!(o.tx(hash).await.inner.max_fee_per_gas(), floor);
}

/// A transaction removed by `evm_revert` is sent again, the same raw transaction, its
/// paid row kept for it: the identity is busy meanwhile. The ledger books the charge
/// of its last receipt only.
#[tokio::test]
async fn a_transaction_removed_by_evm_revert_is_sent_again() {
    let (o, path) = (Onboarding::new(true).await, db("reorg"));
    let r = o.start(&path).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let hashes = o.settle(&r, id, included).await.tx_hashes;
    let booked = || {
        let stats = relayer::stats::stats(&path).unwrap();
        (stats.spent, stats.repaid)
    };
    let cost = async || {
        let receipt = o.receipt(hashes[0]).await;
        gas_cost(&receipt)
    };
    let net = o.refund() - o.value;
    assert_eq!(booked(), (cost().await, net));
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    assert!(!o.mined(hashes[0]).await);
    let late = o.onboard(&r, o.longest() - 1).await;
    assert!(
        matches!(late, Err(Refusal::IdentityBusy { .. })),
        "{late:?}"
    );
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    r.tick().await.unwrap();
    assert_eq!(booked(), (U256::ZERO, U256::ZERO), "kept a removed charge");
    let again = o.settle(&r, id, included).await;
    assert!(o.mined(hashes[0]).await, "not sent again");
    assert_eq!(again.tx_hashes, hashes);
    assert_eq!(
        booked(),
        (cost().await, net),
        "not re-charged at its new receipt"
    );
    assert!(!r.paused());
}

/// A node that fails to run a batch's cuts refuses its relay as `Node`, not as the
/// request's gas limit.
#[tokio::test]
async fn a_node_error_running_the_cuts_refuses_as_the_node() {
    let o = Onboarding::new(true).await;
    let r = o.racing(CUTS_DOWN, "cuts-down").await;
    let refused = r.relay(&o.request_for(&o.onboarding()).await).await;
    assert!(matches!(refused, Err(Refusal::Node(_))), "{refused:?}");
}

/// A reorg that removes a send charged at its worst leaves the key's nonce behind the
/// ledger with none of ours in flight: sending pauses, the tick failing, until that
/// nonce is mined.
#[tokio::test]
async fn a_nonce_behind_the_ledger_with_none_in_flight_pauses_sending() {
    let (mut o, path) = (Onboarding::new(true).await, db("behind"));
    let (r, mode) = o.armable(&path).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    let raw = o.owner.get_raw_transaction_by_hash(hash).await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    o.owner.evm_mine(None).await.unwrap(); // the send mined
    mode.store(GARBLED, Ordering::Relaxed);
    for _ in 1..o.config().node_error_ticks {
        r.tick().await.expect_err("no parse error");
    }
    r.tick().await.unwrap(); // charged at its worst
    let failed = r.status(id).await.unwrap().status;
    assert!(matches!(failed, Status::Failed(_)), "{failed:?}");
    assert!(o.owner.anvil_revert(snapshot).await.unwrap()); // the send removed
    mode.store(0, Ordering::Relaxed);
    let e = r.tick().await.expect_err("sending waits unpaused");
    assert!(r.paused(), "{e}");
    o.other_identity(1).await;
    let refused = r.relay(&o.request_for(&o.onboarding()).await).await;
    assert!(matches!(refused, Err(Refusal::Paused)), "{refused:?}");
    let pool = o.owner.get_transaction_by_hash(hash).await.unwrap();
    if pool.is_none() {
        let _pending = o.owner.send_raw_transaction(&raw.unwrap()).await.unwrap();
    }
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap();
    assert!(!r.paused(), "paused with the nonce mined");
}

/// A queued request whose cap from R falls below the pinned base fee's growth over the
/// window while it waits behind a send fails `RefundTooLow` unsent once that send is
/// cancelled, and the next is sent in the same tick.
#[tokio::test]
async fn a_request_priced_out_while_queued_fails_and_the_next_is_sent() {
    let mut o = Onboarding::new(true).await;
    let mut r = o.start(&db("outbid")).await.unwrap();
    r.failing_tick = Duration::MAX;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let ahead = o.queue(&r).await;
    r.tick().await.unwrap();
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let header = latest.unwrap().unwrap().header;
    let base = u128::from(header.base_fee_per_gas.unwrap());
    let refund = o.value + U256::from(GAS_LIMIT) * U256::from(10 * base);
    o.other_identity(1).await;
    let low = o.request_for(&o.batch(o.repay(refund))).await;
    let low = r.relay(&low).await.unwrap();
    o.other_identity(2).await;
    let next = o.queue(&r).await;
    o.base_fee(100 * base).await;
    let late = header.timestamp + o.config().inclusion_window.as_secs();
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    o.settle(&r, ahead, |s| matches!(s, Status::Cancelled))
        .await;
    let report = r.status(low).await.unwrap();
    let failed = matches!(report.status, Status::Failed(Refusal::RefundTooLow { .. }));
    assert!(failed && report.tx_hashes.is_empty(), "{:?}", report.status);
    assert!(matches!(r.status(next).await.unwrap().status, Status::Sent));
    o.settle(&r, next, included).await;
}

/// A request whose deadline no longer covers the window fails unsent at its send.
#[tokio::test]
async fn a_request_expired_before_its_send_fails_unsent() {
    let o = Onboarding::new(true).await;
    let r = o.start(&db("stale")).await.unwrap();
    let (now, calls) = (o.now().await, encode_executions(&o.onboarding()));
    let request = o.request(o.sign_until(calls, o.value, now, now + o.longest()));
    let id = r.relay(&request).await.unwrap();
    let late = now + o.longest() - 2;
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let expired = matches!(report.status, Status::Failed(Refusal::Expired));
    assert!(expired, "{:?}", report.status);
    assert!(
        report.tx_hashes.is_empty() && o.relayer_nonce().await == 0,
        "sent"
    );
    let again = r.relay(&request).await;
    assert!(
        matches!(again, Err(Refusal::Expired)),
        "not checked again: {again:?}"
    );
}

/// A landed send whose receipt is read after a restart, refunded to the wei after its
/// cost and `l1Fee`, charges no loss: the ledger counts its surplus.
#[tokio::test]
async fn a_refunded_send_read_after_a_restart_charges_no_loss() {
    let (o, path) = (Onboarding::new(true).await, db("ledger"));
    let r = o.start(&path).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    r.tick().await.unwrap();
    o.owner.evm_mine(None).await.unwrap(); // mined, its receipt unread
    drop(r);
    let l1 = Racing(o.relayer.clone(), std::sync::Arc::new(L1_WEI.into()));
    let start = async || Relayer::start(l1.clone(), o.config(), &path).await;
    let r = unlocked(async || start().await.map_err(|e| e.to_string()));
    let r = r.await.unwrap();
    o.settle(&r, id, included).await;
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats.pending, stats.debt),
        (0, U256::ZERO),
        "charged a refunded send"
    );
    assert_eq!(stats.repaid, o.refund() - o.value, "not repaid R - value");
    assert!(stats.spent < stats.repaid, "no surplus");
}

/// A balance below `min_balance` pauses sending, even one that covers the send, and
/// leaves it queued with no nonce; funded to the floor, the next tick sends.
#[tokio::test]
async fn an_underfunded_relayer_pauses_before_its_send() {
    let (o, floor) = (Onboarding::new(true).await, U256::from(CLAIMED));
    let config = Config {
        min_balance: floor,
        ..o.config()
    };
    let r = Relayer::start(o.relayer.clone(), config, &db("underfunded")).await;
    let r = r.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    // The value, not its gas; then the send's cost, below the floor.
    for balance in [o.value, floor - U256::ONE] {
        o.set_balance(o.relayer_address, balance).await;
        let refused = r.tick().await.expect_err("sent underfunded").to_string();
        assert!(refused.contains("min_balance"), "{refused}");
        assert!(r.paused(), "no pause");
        let report = r.status(id).await.unwrap();
        let queued =
            matches!(report.status, Status::Queued) && report.tx_hashes.is_empty();
        assert!(queued && o.relayer_nonce().await == 0, "sent");
    }
    o.set_balance(o.relayer_address, floor).await;
    o.settle(&r, id, included).await;
    assert!(!r.paused(), "paused while funded");
}

/// A first send the node refuses for itself fails its request unpaused, its nonce sent
/// by the next in the same tick.
#[tokio::test]
async fn a_first_send_the_node_refuses_fails_and_the_next_is_sent() {
    let mut o = Onboarding::new(true).await;
    let (mut r, mode) = o.armable(&db("oversized")).await;
    r.failing_tick = Duration::MAX;
    let id = o.queue(&r).await;
    o.other_identity(1).await;
    let next = o.queue(&r).await;
    mode.store(OVERSIZED, Ordering::Relaxed);
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let failed = |e: &str| e.contains("OversizedData");
    let failed = matches!(&report.status, Status::Failed(Refusal::Node(e)) if failed(e));
    assert!(failed && report.tx_hashes.is_empty(), "{:?}", report.status);
    assert!(!r.paused(), "paused by one request");
    let sent = r.status(next).await.unwrap().tx_hashes;
    assert_eq!(
        o.tx(sent[0]).await.inner.nonce(),
        0,
        "not at the freed nonce"
    );
}

/// Sends the node refuses slowly fail one after another until the tick has run
/// `failing_tick`, 5 seconds by default; the rest wait for the next tick.
#[tokio::test]
async fn a_tick_of_failing_sends_ends_with_the_rest_queued() {
    // A stall ends a tick sooner, never later.
    for (limit, fail) in [(SLOWLY * 2, 1..=2), (Duration::MAX, 3..=3)] {
        let mut o = Onboarding::new(true).await;
        let (mut r, mode) = o.armable(&db("slow")).await;
        assert_eq!(r.failing_tick, Duration::from_secs(5));
        r.failing_tick = limit;
        let mut ids = vec![o.queue(&r).await];
        for n in 1..=2 {
            o.other_identity(n).await;
            ids.push(o.queue(&r).await);
        }
        mode.store(SLOW, Ordering::Relaxed);
        r.tick().await.unwrap();
        let mut statuses = Vec::new();
        for id in &ids {
            statuses.push(r.status(*id).await.unwrap().status);
        }
        let failed = |s: &&Status| matches!(s, Status::Failed(Refusal::Node(_)));
        let failed = statuses.iter().take_while(failed).count();
        assert!(fail.contains(&failed), "{limit:?}: {statuses:?}");
        let queued = |s: &Status| matches!(s, Status::Queued);
        assert!(statuses[failed..].iter().all(queued), "{statuses:?}");
    }
}

/// A batch that lands in a block that arrives during the tick, seconds after the head the
/// tick reads, still gets its second step.
#[tokio::test]
async fn a_batch_in_a_block_that_arrives_mid_tick_gets_its_second_step() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let (r, mode) = o.armable(&db("arrives")).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let op = IWebWallet::setRootDelayCall::new((5,)).abi_encode();
    let queue = IWebWallet::queueRootCall::new((op.into(),)).abi_encode();
    let calls = vec![
        call(o.wallet, U256::ZERO, queue),
        o.repay(U256::from(CLAIMED / 100)),
    ];
    let b = Batch(calls, U256::ZERO, vec![&o.k], None);
    let draft = relayer::quote::Draft {
        wallet: o.wallet,
        create: None,
        data: o.authorize(&b, None).await,
    };
    let q = r.quote(&draft).await.unwrap();
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    let request = o.request_at(&data, q.gas_limit).await;
    let id = r.relay(&request).await.unwrap();
    r.tick().await.unwrap();
    mode.store(ARRIVES, Ordering::Relaxed);
    for _ in 0..4 {
        r.tick().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
    }
    let report = r.status(id).await.unwrap();
    assert!(
        matches!(report.status, Status::Included { .. }),
        "{report:?}"
    );
    let wallet = IWebWallet::new(o.wallet, &o.owner);
    let delay = wallet.rootDelay().call().await.unwrap();
    assert_eq!(delay, 5, "{:?}", report.root);
}

/// A send after a failed one in the same tick is checked at the head then: one whose
/// deadline no longer covers the window from it is not sent.
#[tokio::test]
async fn a_send_after_a_failed_one_is_checked_at_the_head_then() {
    let mut o = Onboarding::new(true).await;
    let (mut r, mode) = o.armable(&db("aged")).await;
    r.failing_tick = Duration::MAX;
    let failing = o.queue(&r).await;
    o.other_identity(1).await;
    let window = o.config().inclusion_window.as_secs();
    let next = o.onboard(&r, window + AGES / 2).await.unwrap();
    mode.store(AGED, Ordering::Relaxed);
    r.tick().await.unwrap();
    let failed = r.status(failing).await.unwrap().status;
    assert!(
        matches!(failed, Status::Failed(Refusal::Node(_))),
        "{failed:?}"
    );
    let next = r.status(next).await.unwrap();
    let expired = matches!(next.status, Status::Failed(Refusal::Expired));
    assert!(expired && next.tx_hashes.is_empty(), "{:?}", next.status);
}

/// A first send the node refuses for now holds the queue unsent; refused for
/// `node_error_ticks` ticks in a row, it fails as `Node`, and the next, refused once, is
/// sent once the node accepts it.
#[tokio::test]
async fn a_first_send_the_node_refuses_for_now_is_tried_again() {
    let mut o = Onboarding::new(true).await;
    let (mut r, mode) = o.armable(&db("full")).await;
    r.failing_tick = Duration::MAX;
    let id = o.queue(&r).await;
    o.other_identity(1).await;
    let next = o.queue(&r).await;
    mode.store(FULL, Ordering::Relaxed);
    for _ in 1..o.config().node_error_ticks {
        let e = r.tick().await.expect_err("no refusal");
        assert!(e.to_string().contains("txpool is full"), "{e}");
        for id in [id, next] {
            let report = r.status(id).await.unwrap();
            let queued = matches!(report.status, Status::Queued);
            assert!(queued && report.tx_hashes.is_empty(), "{:?}", report.status);
        }
    }
    r.tick().await.expect_err("the next not refused");
    let failed = r.status(id).await.unwrap().status;
    assert!(
        matches!(failed, Status::Failed(Refusal::Node(_))),
        "{failed:?}"
    );
    mode.store(0, Ordering::Relaxed);
    o.settle(&r, next, included).await;
    assert!(!r.paused(), "paused by a full pool");
}

/// A node that stops answering drops a tick at `tick_timeout`; the next tick runs.
#[tokio::test]
async fn a_tick_the_node_stalls_times_out() {
    let o = Onboarding::new(true).await;
    let config = Config {
        tick_timeout: std::time::Duration::from_secs(1),
        ..o.config()
    };
    let mode = std::sync::Arc::new(AtomicU8::new(0));
    let racing = Racing(o.relayer.clone(), mode.clone());
    let r = Relayer::start(racing, config, &db("stall")).await.unwrap();
    mode.store(HANG, Ordering::Relaxed);
    let ticked = tokio::time::timeout(std::time::Duration::from_secs(5), r.tick());
    let e = ticked
        .await
        .expect("the tick hung")
        .expect_err("no node answered");
    assert!(e.to_string().contains("tick_timeout"), "{e}");
    mode.store(0, Ordering::Relaxed);
    r.tick().await.unwrap();
}

/// A first send the node refuses as underpriced against a pending transaction of the
/// key is uncommitted, queued again, and pauses.
#[tokio::test]
async fn a_refused_first_send_is_queued_again_and_pauses() {
    let o = Onboarding::new(true).await;
    let r = o.start(&db("refused")).await.unwrap();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    // A pending transaction at nonce 0 that the send cannot replace.
    let gwei = 1_000_000_000;
    let ahead = TransactionRequest::default()
        .with_to(o.relayer_address)
        .with_max_fee_per_gas(1000 * gwei)
        .with_max_priority_fee_per_gas(100 * gwei);
    let pending = o.relayer.send_transaction(ahead).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    let refused = r.tick().await.expect_err("refusal unreported").to_string();
    assert!(refused.contains("refused"), "{refused}");
    let report = r.status(id).await.unwrap();
    assert!(
        matches!(report.status, Status::Queued),
        "{:?}",
        report.status
    );
    assert!(
        report.tx_hashes.is_empty() && r.paused(),
        "sent or unpaused"
    );
    // Its nonce free again: still paused, nothing sent.
    let ahead = *pending.tx_hash();
    o.owner.anvil_drop_transaction(ahead).await.unwrap();
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    assert!(report.tx_hashes.is_empty(), "sent while paused");
}

/// A first send refused as `ReplacementNotAllowed`, in camelCase, is queued again and
/// pauses.
#[tokio::test]
async fn a_send_refused_in_camel_case_as_a_replacement_pauses() {
    let o = Onboarding::new(true).await;
    let (r, mode) = o.armable(&db("not-allowed")).await;
    let id = o.queue(&r).await;
    mode.store(NOT_ALLOWED, Ordering::Relaxed);
    let refused = r.tick().await.expect_err("refusal unreported").to_string();
    assert!(refused.contains("ReplacementNotAllowed"), "{refused}");
    let report = r.status(id).await.unwrap();
    let queued = matches!(report.status, Status::Queued);
    assert!(queued && report.tx_hashes.is_empty(), "{:?}", report.status);
    assert!(r.paused(), "not paused");
}

/// The key's nonce taken between the pinned block and the broadcast: the node answers
/// "nonce too low", which names no pool refusal, so the send stays committed, as a
/// gateway that sent it again would answer; its nonce, mined with no receipt of ours,
/// pauses sending `receipt_lag_blocks` later, nothing signed past it.
#[tokio::test]
async fn a_nonce_taken_before_broadcast_keeps_its_commit_and_pauses() {
    let o = Onboarding::new(true).await;
    let r = o.racing(RACE, "low").await;
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let kept = matches!(report.status, Status::Sent) && report.tx_hashes.len() == 1;
    assert!(kept, "{:?}", report.status);
    for lag in 0..=o.config().receipt_lag_blocks {
        assert!(!r.paused(), "paused {lag} blocks after a missing receipt");
        r.tick().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
    }
    r.tick().await.unwrap();
    assert!(r.paused(), "no pause on the taken nonce");
    assert_eq!(o.relayer_nonce().await, 1, "signed past the taken nonce");
}

/// A first send the node holds despite an error answer or a transport error keeps its
/// commit, sent with one hash, and lands.
#[tokio::test]
async fn a_first_send_the_node_holds_despite_an_error_keeps_its_commit() {
    for mode in [ECHO, LOST] {
        let o = Onboarding::new(true).await;
        let r = o.racing(mode, "echo").await;
        let id = o.queue(&r).await;
        r.tick().await.unwrap();
        let report = r.status(id).await.unwrap();
        let sent = matches!(report.status, Status::Sent) && report.tx_hashes.len() == 1;
        assert!(sent, "{mode}: {:?}", report.status);
        o.settle(&r, id, included).await;
        o.assert_onboarded(o.refund()).await;
    }
}

/// A node error on a send's run holds the queue for `node_error_ticks` ticks, then
/// fails it unsent as `Node`; one naming funds fails it at once.
#[tokio::test]
async fn a_node_error_on_a_run_fails_its_send_after_its_ticks() {
    let o = Onboarding::new(true).await;
    for (mode, ticks) in [(STALL, o.config().node_error_ticks), (BROKE, 1)] {
        let path = db("node");
        let id = o.queue(&o.start(&path).await.unwrap()).await;
        let failing = Racing(o.relayer.clone(), std::sync::Arc::new(mode.into()));
        let start = async || Relayer::start(failing.clone(), o.config(), &path).await;
        let r = unlocked(async || start().await.map_err(|e| e.to_string()));
        let r = r.await.unwrap();
        for _ in 1..ticks {
            r.tick().await.expect_err("no node error");
            let held = r.status(id).await.unwrap().status;
            assert!(matches!(held, Status::Queued), "{held:?}");
        }
        r.tick().await.unwrap();
        let report = r.status(id).await.unwrap();
        let node = matches!(report.status, Status::Failed(Refusal::Node(_)));
        assert!(node && report.tx_hashes.is_empty(), "{:?}", report.status);
    }
}

/// With the max cancel fee under twice the base fee, a cancel's cap is that max.
#[tokio::test]
async fn a_cancel_is_capped_at_the_max_cancel_fee() {
    let o = Onboarding::new(true).await;
    let config = Config {
        max_fee_percent: 100,
        max_cancel_fee_percent: 150,
        ..o.config()
    };
    let r = Relayer::start(o.relayer.clone(), config, &db("max-cancel")).await;
    let r = r.unwrap();
    let (id, ..) = o.priced_out(&r, 100).await;
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let base = latest.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    let report = r.status(id).await.unwrap();
    let cancel = o.tx(report.tx_hashes[1]).await.inner;
    assert_eq!(cancel.max_fee_per_gas(), u128::from(base) * 3 / 2);
}

/// A balance the node cannot serve at a receipt's block leaves its loss pending, no
/// debt yet, and another batch of the identity not accepted: charged once read, a dust
/// transfer in its block still refunded, or `receipt_lag_blocks` later as its gas,
/// the relayer's own.
#[tokio::test]
async fn a_loss_is_pending_until_its_balances_are_read() {
    for read in [true, false] {
        let (o, path) = (Onboarding::new(true).await, db("blind"));
        let (r, mode) = o.armable(&path).await;
        let lost = || r.debt().unwrap();
        let pending = || relayer::stats::stats(&path).unwrap().pending;
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        let id = o.queue(&r).await;
        r.tick().await.unwrap();
        let dust = TransactionRequest::default().with_to(o.relayer_address);
        let _dust = o
            .owner
            .send_transaction(dust.with_value(U256::ONE))
            .await
            .unwrap();
        mode.store(BLIND, Ordering::Relaxed);
        let report = o.settle(&r, id, included).await;
        r.tick().await.unwrap();
        assert_eq!((pending(), lost()), (1, U256::ZERO), "charged before read");
        let again = r.relay(&o.session_request().await).await;
        let busy = matches!(again, Err(Refusal::IdentityBusy { id: busy }) if busy == id);
        assert!(busy, "relayed again uncharged: {again:?}");
        if read {
            mode.store(0, Ordering::Relaxed);
        } else {
            let Status::Included { block, .. } = report.status else {
                panic!()
            };
            let head = o.owner.get_block_number().await.unwrap();
            let lag = block + o.config().receipt_lag_blocks - head;
            o.owner.anvil_mine(Some(lag - 1), None).await.unwrap();
            r.tick().await.unwrap();
            assert_eq!(pending(), 1, "charged before its lag");
            o.owner.anvil_mine(Some(1), None).await.unwrap();
        }
        r.tick().await.unwrap();
        assert_eq!(pending(), 0, "uncharged");
        let receipt = o.receipt(report.tx_hashes[0]).await;
        let unrefunded = gas_cost(&receipt);
        let stats = relayer::stats::stats(&path).unwrap();
        let repaid = if read {
            o.refund() - o.value
        } else {
            U256::ZERO
        };
        let booked = (lost(), stats.spent, stats.repaid);
        assert_eq!(booked, (U256::ZERO, unrefunded, repaid), "{read}");
    }
}

/// A receipt the node fails to serve holds the queue uncharged. One that does not parse
/// of a mined send holds it for `node_error_ticks` ticks, then its request fails as
/// `Node`, charged at its send's worst cost without its value from the ledger alone,
/// to the relayer's spent, not its identity's debt. A retry of the landed batch is
/// refused and keeps the charge.
#[tokio::test]
async fn an_unparsed_receipt_fails_charged_at_its_worst_after_its_ticks() {
    let (o, path) = (Onboarding::new(true).await, db("garbled"));
    let (r, mode) = o.armable(&path).await;
    let charged = || {
        let stats = relayer::stats::stats(&path).unwrap();
        (stats.debt, stats.spent)
    };
    let request = o.request_for(&o.onboarding()).await;
    let id = r.relay(&request).await.unwrap();
    r.tick().await.unwrap();
    o.owner.evm_mine(None).await.unwrap(); // the send mined
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    mode.store(DOWN, Ordering::Relaxed); // a node error is never charged
    for _ in 0..=o.config().node_error_ticks {
        r.tick().await.expect_err("no node error");
    }
    mode.store(GARBLED, Ordering::Relaxed);
    let ledger = rusqlite::Connection::open(&path).unwrap();
    ledger
        .execute("UPDATE identities SET send = x'00'", [])
        .unwrap();
    for _ in 1..o.config().node_error_ticks {
        r.tick().await.expect_err("no parse error");
    }
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let node = matches!(report.status, Status::Failed(Refusal::Node(_)));
    assert!(node, "{:?}", report.status);
    let t = o.tx(hash).await.inner;
    let worst = U256::from(t.gas_limit()) * U256::from(t.max_fee_per_gas());
    assert!(o.value > U256::ZERO);
    let relayers = (U256::ZERO, worst);
    assert_eq!(
        charged(),
        relayers,
        "not the relayer's, at its worst less its value"
    );
    assert_eq!(r.debt().unwrap(), U256::ZERO);
    let retry = Request {
        create: None,
        gas_limit: o.config().session_gas_limit,
        ..request
    };
    let again = r.relay(&retry).await.err();
    let Some(Refusal::Reverted { error: Some(e), .. }) = again else {
        panic!("a landed batch relayed again: {again:?}")
    };
    assert_eq!(e.name(), "DigestSpent");
    assert_eq!(charged(), relayers, "a failed retry is charged");
}

/// Strikes count in a row per request, apart for its run and its receipt, and from
/// zero for a request queued again: a send struck short of `node_error_ticks` and a
/// landed send's unparsed receipt between readable or missing ones charge nothing.
#[tokio::test]
async fn strikes_reset_and_count_apart() {
    let (o, path) = (Onboarding::new(true).await, db("strikes"));
    let (r, mode) = o.armable(&path).await;
    let n = o.config().node_error_ticks;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let request = o.request_for(&o.onboarding()).await;
    let id = r.relay(&request).await.unwrap();
    let ticks = async |m: u8, k: u32| {
        mode.store(m, Ordering::Relaxed);
        for _ in 0..k {
            r.tick().await.expect_err("no strike");
        }
        mode.store(0, Ordering::Relaxed);
        r.tick().await.unwrap();
    };
    let funded = o.relayer.get_balance(o.relayer_address).await.unwrap();
    mode.store(STALL, Ordering::Relaxed);
    for _ in 1..n {
        r.tick().await.expect_err("no strike");
    }
    o.set_balance(o.relayer_address, U256::ONE).await;
    ticks(0, 0).await;
    let status = r.status(id).await.unwrap().status;
    assert!(matches!(
        status,
        Status::Failed(Refusal::RelayerUnderfunded { .. })
    ));
    o.set_balance(o.relayer_address, funded).await;
    r.relay(&request).await.unwrap();
    ticks(STALL, n - 1).await;
    o.owner.evm_mine(None).await.unwrap(); // landed; its balances unread when readable
    let garbled = async |k: u32, then: u8| {
        mode.store(GARBLED, Ordering::Relaxed);
        for _ in 0..k {
            r.tick().await.expect_err("no strike");
        }
        mode.store(then, Ordering::Relaxed);
        r.tick().await.unwrap();
    };
    garbled(n - 1, BLIND).await;
    garbled(n - 1, GONE).await;
    garbled(1, BLIND).await;
    let status = r.status(id).await.unwrap().status;
    assert!(matches!(status, Status::Included { .. }), "{status:?}");
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(stats.pending, 1, "charged");
}

/// A receipt that does not parse for a send not yet mined holds no charge: the send
/// stays watched, struck past `node_error_ticks`, and is cancelled when its window ends.
/// Once its cancel is mined it is charged at its worst to the relayer, and a retry,
/// whose batch never landed, is queued, the charge kept.
#[tokio::test]
async fn an_unparsed_receipt_of_an_unmined_send_is_watched_and_cancelled() {
    let (o, path) = (Onboarding::new(true).await, db("unmined-garbled"));
    let (r, mode) = o.armable(&path).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let request = o.request_for(&o.onboarding()).await;
    let id = r.relay(&request).await.unwrap();
    r.tick().await.unwrap();
    let send = o.tx(r.status(id).await.unwrap().tx_hashes[0]).await.inner;
    let late = o.now().await + o.config().inclusion_window.as_secs();
    mode.store(GARBLED, Ordering::Relaxed);
    for _ in 0..=o.config().node_error_ticks {
        r.tick().await.expect_err("no parse error");
    }
    assert!(matches!(r.status(id).await.unwrap().status, Status::Sent));
    o.base_fee(send.max_fee_per_gas() * 10).await;
    o.owner.anvil_set_next_block_timestamp(late).await.unwrap();
    o.owner.evm_mine(None).await.unwrap();
    r.tick().await.expect_err("no parse error"); // its cancel's broadcast disarms
    let hashes = r.status(id).await.unwrap().tx_hashes;
    assert_eq!(hashes.len(), 2, "not cancelled");
    mode.store(GARBLED, Ordering::Relaxed);
    o.owner.evm_mine(None).await.unwrap();
    assert!(o.mined(hashes[1]).await && !o.mined(hashes[0]).await);
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    assert!(
        matches!(status, Status::Failed(Refusal::Node(_))),
        "{status:?}"
    );
    let charged = || {
        let stats = relayer::stats::stats(&path).unwrap();
        (stats.debt, stats.spent)
    };
    // The most either costs in gas, without the value the send fronts.
    let cancel = o.tx(hashes[1]).await.inner;
    let gas = |limit: u64, cap: u128| U256::from(limit) * U256::from(cap);
    let worst = gas(send.gas_limit(), send.max_fee_per_gas())
        .max(gas(cancel.gas_limit(), cancel.max_fee_per_gas()));
    assert!(o.value > U256::ZERO);
    assert_eq!(charged(), (U256::ZERO, worst), "not the relayer's worst");
    assert_eq!(r.relay(&request).await.unwrap(), id, "not queued");
    assert_eq!(charged(), (U256::ZERO, worst), "a retry dropped the charge");
}

/// An included request whose receipt no longer parses while its loss is pending is
/// struck, then charged to the relayer at its worst without its value, and the ticks
/// go on.
#[tokio::test]
async fn an_unparsed_receipt_of_a_pending_loss_is_charged_after_its_ticks() {
    let (o, path) = (Onboarding::new(true).await, db("pending-garbled"));
    let (r, mode) = o.armable(&path).await;
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    mode.store(BLIND, Ordering::Relaxed);
    let report = o.settle(&r, id, included).await;
    mode.store(GARBLED, Ordering::Relaxed);
    for _ in 1..o.config().node_error_ticks {
        r.tick().await.expect_err("no parse error");
    }
    r.tick().await.unwrap();
    r.tick().await.unwrap();
    let stats = relayer::stats::stats(&path).unwrap();
    let t = o.tx(report.tx_hashes[0]).await.inner;
    let worst = U256::from(t.gas_limit()) * U256::from(t.max_fee_per_gas());
    assert_eq!(
        (stats.pending, stats.debt, stats.spent),
        (0, U256::ZERO, worst)
    );
    assert!(included(&r.status(id).await.unwrap().status));
}

/// A charged loss whose request a lagging node shows in flight again is not charged
/// again: here its balances no longer read, which would leave it pending.
#[tokio::test]
async fn a_charged_loss_is_not_recomputed() {
    let (o, path) = (Onboarding::new(true).await, db("lagging"));
    let (r, mode) = o.armable(&path).await;
    let id = o.queue(&r).await;
    o.settle(&r, id, included).await;
    r.tick().await.unwrap();
    let charged = || {
        let stats = relayer::stats::stats(&path).unwrap();
        (stats.pending, stats.debt)
    };
    let before = charged();
    assert_eq!(before.0, 0, "no loss charged");
    mode.store(LAGGING, Ordering::Relaxed);
    r.tick().await.unwrap();
    assert_eq!(charged(), before, "charged again");
}

/// A send in flight at start, its base fee risen above its cap and its deadline the
/// longest a quote allows, is cancelled a window after the start, and the next is sent.
#[tokio::test]
async fn a_resumed_send_priced_out_is_cancelled_after_its_window() {
    let (mut o, path) = (Onboarding::new(true).await, db("resumed-priced-out"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&path).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    r.tick().await.unwrap();
    let cap = o
        .tx(r.status(id).await.unwrap().tx_hashes[0])
        .await
        .inner
        .max_fee_per_gas();
    drop(r);
    let r = o.restart(&path).await.unwrap();
    o.other_identity(1).await;
    let next = o.onboard(&r, o.longest()).await.unwrap();
    let (now, window) = (o.now().await, o.config().inclusion_window.as_secs());
    for at in [2, 2 + window, 4 + window, 6 + window, 8 + window] {
        o.mine_at(now + at, Some(cap * 100)).await;
        r.tick().await.unwrap();
    }
    let status = r.status(id).await.unwrap().status;
    assert!(matches!(status, Status::Cancelled), "{status:?}");
    let status = r.status(next).await.unwrap().status;
    assert!(
        !matches!(status, Status::Queued),
        "the next waits: {status:?}"
    );
}

/// A send in flight at start that the node lost is sent again while its batch runs a
/// window from the start, though not until its deadline.
#[tokio::test]
async fn a_resumed_send_is_sent_again_while_it_runs() {
    let (o, path) = (Onboarding::new(true).await, db("resumed-runs"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&path).await.unwrap();
    let now = o.now().await;
    let proof = Address::repeat_byte(0x99);
    let until = now + o.config().inclusion_window.as_secs() + 4;
    o.set_code(proof, &format!("63{:08x}4211600b57005b5f5ffd", until))
        .await;
    let mut calls = o.onboarding();
    calls.push(call(proof, U256::ZERO, vec![1]));
    let data = o.sign_until(encode_executions(&calls), o.value, now, now + o.longest());
    let id = r.relay(&o.request(data)).await.unwrap();
    r.tick().await.unwrap();
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    o.owner.anvil_drop_transaction(hash).await.unwrap();
    drop(r);
    let r = o.restart(&path).await.unwrap();
    r.tick().await.unwrap();
    let report = o.settle(&r, id, included).await;
    assert_eq!(report.tx_hashes, [hash], "cancelled");
}

/// A paid send a reorg removes after its window is sent again, across a restart too.
#[tokio::test]
async fn a_send_a_reorg_removes_past_its_window_is_sent_again() {
    for restart in [false, true] {
        let (o, path) = (Onboarding::new(true).await, db("reorg-past-window"));
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        let r = o.start(&path).await.unwrap();
        let id = o.onboard(&r, o.longest()).await.unwrap();
        let sent_at = o.now().await;
        r.tick().await.unwrap();
        let snap = o.owner.anvil_snapshot().await.unwrap();
        o.owner.evm_mine(None).await.unwrap();
        r.tick().await.unwrap();
        let r = if restart {
            drop(r);
            o.restart(&path).await.unwrap()
        } else {
            r
        };
        assert!(o.owner.anvil_revert(snap).await.unwrap());
        o.owner.anvil_drop_all_transactions().await.unwrap();
        o.mine_at(sent_at + o.config().inclusion_window.as_secs() + 1, None)
            .await;
        r.tick().await.unwrap();
        let report = o.settle(&r, id, included).await;
        assert_eq!(report.tx_hashes.len(), 1, "cancelled, restart {restart}");
    }
}

/// An uncharged send whose receipt vanishes while its nonce is still mined has a window
/// from then: unmined past its first one, it is sent again, not cancelled.
#[tokio::test]
async fn an_uncharged_send_a_reorg_removes_past_its_window_is_sent_again() {
    let (o, path) = (Onboarding::new(true).await, db("gone-past-window"));
    let (r, mode) = o.armable(&path).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.onboard(&r, o.longest()).await.unwrap();
    let late = o.now().await + o.config().inclusion_window.as_secs() + 1;
    r.tick().await.unwrap();
    let snap = o.owner.anvil_snapshot().await.unwrap();
    o.mine_at(late, None).await;
    mode.store(BLIND, Ordering::Relaxed);
    r.tick().await.unwrap();
    assert!(included(&r.status(id).await.unwrap().status));
    mode.store(GONE, Ordering::Relaxed); // the receipt first, its nonce still mined
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    assert!(matches!(status, Status::Sent), "{status:?}");
    mode.store(0, Ordering::Relaxed);
    assert!(o.owner.anvil_revert(snap).await.unwrap());
    o.owner.anvil_drop_all_transactions().await.unwrap();
    o.mine_at(late + 1, None).await;
    r.tick().await.unwrap();
    assert_eq!(r.status(id).await.unwrap().tx_hashes.len(), 1, "cancelled");
    o.settle(&r, id, included).await;
}

/// A send in flight at start whose deadline comes before a window's end is sent again,
/// and cancelled at the deadline.
#[tokio::test]
async fn a_resumed_send_is_cancelled_at_its_deadline() {
    let (o, path) = (Onboarding::new(true).await, db("resumed-deadline"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&path).await.unwrap();
    let now = o.now().await;
    let id = o
        .onboard(&r, o.config().inclusion_window.as_secs() + 3)
        .await
        .unwrap();
    r.tick().await.unwrap();
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    let cap = o.tx(hash).await.inner.max_fee_per_gas();
    o.owner.anvil_drop_transaction(hash).await.unwrap();
    drop(r);
    let r = o.restart(&path).await.unwrap();
    o.mine_at(now + 4, None).await;
    r.tick().await.unwrap();
    let back = o.owner.get_transaction_by_hash(hash).await.unwrap();
    assert!(back.is_some(), "not sent again before its deadline");
    assert_eq!(
        r.status(id).await.unwrap().tx_hashes.len(),
        1,
        "cancelled before its deadline"
    );
    o.mine_at(
        now + o.config().inclusion_window.as_secs() + 3,
        Some(cap * 100),
    )
    .await;
    r.tick().await.unwrap();
    assert_eq!(
        r.status(id).await.unwrap().tx_hashes.len(),
        2,
        "not cancelled at its deadline"
    );
    o.settle(&r, id, |s| matches!(s, Status::Cancelled)).await;
}

/// A send the node took and never answered is in the ledger when its tick is dropped.
#[tokio::test]
async fn a_send_dropped_mid_broadcast_is_committed() {
    let o = Onboarding::new(true).await;
    let r = o.racing(SILENT, "silent").await;
    let id = o.queue(&r).await;
    let cut = tokio::time::timeout(std::time::Duration::from_secs(4), r.tick()).await;
    let report = r.status(id).await.unwrap();
    let sent = matches!(report.status, Status::Sent) && report.tx_hashes.len() == 1;
    assert!(sent, "cut {}: {:?}", cut.is_err(), report.status);
    let hash = report.tx_hashes[0];
    let report = o.settle(&r, id, included).await;
    assert_eq!(report.tx_hashes, [hash]);
}

/// A send landed unrefunded whose balances stay unread past `receipt_lag_blocks` is
/// charged its cost to the relayer, not its identity: the debt it was admitted to
/// repay is cleared, it is no failed repay, and the wallet's next batch owes nothing.
#[tokio::test]
async fn unread_balances_charge_their_cost() {
    let (o, path) = (Onboarding::new(true).await, db("unread"));
    let (r, mode) = o.armable(&path).await;
    let owed = U256::from(1_000_000_000u64);
    owe(&path, o.identity(), owed);
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    o.set_code(o.wallet, "00").await; // STOP: mined, no refund
    mode.store(BLIND, Ordering::Relaxed);
    let report = o.settle(&r, id, included).await;
    let lag = o.config().receipt_lag_blocks;
    o.owner.anvil_mine(Some(lag), None).await.unwrap();
    r.tick().await.unwrap();
    mode.store(0, Ordering::Relaxed);
    let receipt = o.receipt(report.tx_hashes[0]).await;
    let cost = gas_cost(&receipt);
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats.debt, stats.spent, stats.repaid),
        (U256::ZERO, cost, U256::ZERO),
        "not the relayer's"
    );
    assert_eq!(
        failed_repays(&path),
        0,
        "an unattributed charge counted as a failed repay"
    );
    o.set_code(o.wallet, "").await;
    let again = o.batch(o.repay(o.refund() + U256::ONE));
    let again = r.relay(&o.request_for(&again).await).await;
    assert!(again.is_ok(), "{again:?}");
}

/// A receipt first read more than `receipt_lag_blocks` after its block still waits for
/// its balances: one failed read charges nothing, and once they read, the unrefunded
/// send is its identity's.
#[tokio::test]
async fn a_late_receipt_is_not_charged_on_one_failed_read() {
    let (o, path) = (Onboarding::new(true).await, db("late-receipt"));
    let (r, mode) = o.armable(&path).await;
    let owed = U256::from(1_000_000_000u64);
    owe(&path, o.identity(), owed);
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    let hash = r.status(id).await.unwrap().tx_hashes[0];
    o.set_code(o.wallet, "00").await; // STOP: mined, no refund
    let lag = o.config().receipt_lag_blocks;
    o.owner.anvil_mine(Some(lag + 2), None).await.unwrap();
    mode.store(BLIND, Ordering::Relaxed);
    r.tick().await.unwrap();
    let stats = || relayer::stats::stats(&path).unwrap();
    assert_eq!(
        (stats().pending, stats().debt),
        (1, owed),
        "charged on one failed read"
    );
    mode.store(0, Ordering::Relaxed);
    r.tick().await.unwrap();
    let lost = gas_cost(&o.receipt(hash).await) + o.value;
    assert_eq!((stats().pending, stats().debt), (0, owed + lost));
}

/// A reverted batch is charged its gas and its receipt's `l1Fee`.
#[tokio::test]
async fn a_loss_counts_the_receipts_l1_fee() {
    let (o, path) = (Onboarding::new(true).await, db("l1-loss"));
    let (r, mode) = o.armable(&path).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let id = o.queue(&r).await;
    r.tick().await.unwrap();
    o.set_code(o.wallet, "60006000fd").await; // REVERT: mined, status 0
    mode.store(L1_WEI, Ordering::Relaxed);
    let reverted = |s: &Status| matches!(s, Status::Included { reverted: true, .. });
    let report = o.settle(&r, id, reverted).await;
    let receipt = o.receipt(report.tx_hashes[0]).await;
    let gas = gas_cost(&receipt);
    let lost = relayer::stats::stats(&path).unwrap().debt;
    assert_eq!(lost, gas + U256::ONE, "not its gas and l1Fee");
}

/// A ledger whose lowest nonce in flight is above the key's mined count is refused at
/// start.
#[tokio::test]
async fn a_mined_count_below_the_lowest_nonce_in_flight_is_refused() {
    let (o, path) = (Onboarding::new(true).await, db("below-lowest"));
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let r = o.start(&path).await.unwrap();
    o.queue(&r).await;
    r.tick().await.unwrap();
    drop(r);
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let ahead =
        "UPDATE identities SET nonce = nonce + 1; UPDATE nonce SET next = next + 1";
    ledger.execute_batch(ahead).unwrap();
    let refused = o.restart(&path).await.err().unwrap();
    assert!(refused.contains("nonce drift"), "{refused}");
}
