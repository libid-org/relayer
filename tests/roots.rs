//! The second step on anvil: the relayer's `executeRoot` of the operation a batch it
//! relayed queued, paid for by that batch's refund.

#![allow(dead_code, unused_imports)]

include!("common/onboarding.rs");

use alloy::primitives::keccak256;
use libid_contracts::deploy::deploy_with_ctor;
use relayer::{
    quote::Quote,
    relay::Root,
};

type Rel = Relayer<DynProvider>;

/// The gas limit of a second step.
const ROOT_GAS: u64 = 150_000;

/// The report of the second step, once there is one.
fn second(report: Report) -> Report {
    match report.root {
        Some(Root::Step(second)) => *second,
        other => panic!("no second step: {other:?}"),
    }
}

/// Leaves the ledger at `path` as a relayer does that stops between queueing a second
/// step and recording its batch as landed. The batch's signed send.
fn unrecorded(path: &Path) -> Vec<u8> {
    let sql = "UPDATE identities SET status = 'sent', block = NULL, block_hash = NULL, \
               reverted = NULL, (spent, refunded, loss, unpaid, unattributed) = \
               (NULL, NULL, NULL, NULL, NULL) WHERE step = 0 RETURNING send";
    let ledger = rusqlite::Connection::open(path).unwrap();
    ledger.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Drops the second steps in the ledger at `.1`, once `.2` arms it, as a send is checked:
/// what a next batch of theirs that is relayed then does to one that was put off.
#[derive(Clone)]
struct Replacing(DynProvider, PathBuf, std::sync::Arc<AtomicUsize>);

impl Provider for Replacing {
    fn root(&self) -> &alloy::providers::RootProvider {
        self.0.root()
    }

    fn fill_and_sign_transaction<'a, 'b>(
        &'a self,
        tx: TransactionRequest,
    ) -> alloy::transports::BoxFuture<
        'b,
        alloy::transports::TransportResult<alloy::consensus::TxEnvelope>,
    >
    where
        'a: 'b,
    {
        if self.2.swap(0, Ordering::Relaxed) == 1 {
            let ledger = rusqlite::Connection::open(&self.1).unwrap();
            let sql = "DELETE FROM identities WHERE step = 1";
            assert_eq!(ledger.execute(sql, []).unwrap(), 1);
        }
        Box::pin(self.0.fill_and_sign_transaction(tx))
    }
}

impl Onboarding {
    /// The wallet onboarded, its session K live, and a relayer on a database `name`.
    /// Blocks are mined only when asked.
    async fn live(name: &str) -> (Self, PathBuf, Rel) {
        Self::live_with(name, |_| ()).await
    }

    /// [`Self::live`], its relayer's configuration changed by `set`.
    async fn live_with(name: &str, set: fn(&mut Config)) -> (Self, PathBuf, Rel) {
        let (o, path) = (Self::new(true).await, db(name));
        o.land(&o.sign(&o.onboarding()).await, o.value).await;
        o.owner.evm_mine(None).await.unwrap();
        o.owner.anvil_set_auto_mine(false).await.unwrap();
        let mut config = o.config();
        set(&mut config);
        let r = Relayer::start(o.relayer.clone(), config, &path).await;
        (o, path, r.unwrap())
    }

    fn at(&self) -> IWebWallet::IWebWalletInstance<&DynProvider> {
        IWebWallet::new(self.wallet, &self.owner)
    }

    async fn delay(&self) -> u32 {
        self.at().rootDelay().call().await.unwrap()
    }

    /// The call of the wallet's batch that queues `op`.
    fn queueing(&self, op: impl SolCall) -> Execution {
        let queue = IWebWallet::queueRootCall::new((op.abi_encode().into(),));
        call(self.wallet, U256::ZERO, queue.abi_encode())
    }

    fn delaying(&self, secs: u32) -> Vec<Execution> {
        vec![self.queueing(IWebWallet::setRootDelayCall::new((secs,)))]
    }

    /// `calls` and a refund of `pays`, quoted by `r` and signed by K.
    async fn signed(
        &self,
        r: &Rel,
        mut calls: Vec<Execution>,
        pays: U256,
    ) -> (Quote, Request) {
        calls.push(self.repay(pays));
        let b = Batch(calls, U256::ZERO, vec![&self.k], None);
        let draft = relayer::quote::Draft {
            wallet: self.wallet,
            create: None,
            data: self.authorize(&b, None).await,
        };
        let q = r.quote(&draft).await.unwrap();
        let data = self.authorize(&b, Some(&q.call_gas)).await;
        let request = self.request_at(&data, q.gas_limit).await;
        (q, request)
    }

    /// `calls` relayed with a refund of 0.01 ether.
    async fn relayed(&self, r: &Rel, calls: Vec<Execution>) -> B256 {
        let (_, request) = self.signed(r, calls, U256::from(CLAIMED / 100)).await;
        r.relay(&request).await.unwrap()
    }

    /// The batch `id` sent and mined by the next block, whose receipt `r` then reads.
    async fn first_step(&self, r: &Rel, id: B256) {
        r.tick().await.unwrap();
        self.owner.evm_mine(None).await.unwrap();
        r.tick().await.unwrap();
        let status = r.status(id).await.unwrap().status;
        assert!(included(&status), "{status:?}");
    }

    /// Ticks and mines until the second step of `id` is `done`; its report.
    async fn settled(&self, r: &Rel, id: B256, done: fn(&Status) -> bool) -> Report {
        for _ in 0..20 {
            let report = r.status(id).await.unwrap();
            match report.root {
                Some(Root::Step(second)) if done(&second.status) => return *second,
                _ => {}
            }
            r.tick().await.unwrap();
            self.owner.evm_mine(None).await.unwrap();
        }
        panic!("unsettled: {:?}", r.status(id).await.unwrap());
    }

    /// `calls` of the wallet signed by K and sent by another account, in the next block.
    async fn aside(&self, calls: Vec<Execution>) {
        let gas = vec![CALL_GAS; calls.len()];
        let b = Batch(calls, U256::ZERO, vec![&self.k], None);
        let data = self.authorize(&b, Some(&gas)).await;
        let batch = self.outer(&data, U256::ZERO).await;
        let batch = batch.from(self._anvil.addresses()[0]);
        let sent = self.owner.send_transaction(batch);
        self.mined(sent.await.unwrap()).await;
    }

    /// A batch whose second step, setting a delay of 5 s, `r` tried and put off. Its
    /// operation, queued again as it got ready, waits for the longest delay again.
    async fn put_off(&self, r: &Rel) -> B256 {
        let most = r.config().max_root_delay.as_secs();
        self.aside(self.delaying(most as u32)).await;
        self.executed_aside(IWebWallet::setRootDelayCall::new((most as u32,)))
            .await;
        let id = self.relayed(r, self.delaying(5)).await;
        self.first_step(r, id).await;
        self.mine_at(self.now().await + most - 1).await;
        self.queued_again().await;
        r.tick().await.unwrap();
        let step = second(r.status(id).await.unwrap()).status;
        assert!(matches!(step, Status::Queued), "{step:?}");
        id
    }

    /// The operation that sets a delay of 5 s, cancelled and queued anew: not ready.
    async fn queued_again(&self) {
        self.aside(vec![self.cancelling(5)]).await;
        self.aside(self.delaying(5)).await;
    }

    /// The call that cancels [`Self::delaying`]'s operation.
    fn cancelling(&self, secs: u32) -> Execution {
        let op = keccak256(IWebWallet::setRootDelayCall::new((secs,)).abi_encode());
        let cancel = IWebWallet::cancelRootCall::new((op,));
        call(self.wallet, U256::ZERO, cancel.abi_encode())
    }

    async fn mined(
        &self,
        sent: alloy::providers::PendingTransactionBuilder<alloy::network::Ethereum>,
    ) {
        self.owner.evm_mine(None).await.unwrap();
        assert!(sent.get_receipt().await.unwrap().status(), "reverted");
    }

    /// The queued operation `op`, executed by another account in the next block.
    async fn executed_aside(&self, op: impl SolCall) {
        let (wallet, id) = (self.at(), keccak256(op.abi_encode()));
        let execute = wallet.executeRoot(id);
        self.mined(execute.send().await.unwrap()).await;
    }

    /// A copy of the wallet's release published as release `version`.
    async fn publish(&self, version: u64) {
        self.owner.anvil_set_auto_mine(true).await.unwrap();
        let (s, artifacts) = (&self.stack, Artifacts::embedded());
        let deploy = async |name: &str, args: Vec<u8>| {
            let code = artifacts.bytecode(name).unwrap();
            let at = deploy_with_ctor(&self.owner, &code, &args, "", None).await;
            at.unwrap()
        };
        let admin = deploy("IdentityAdmin", vec![]).await;
        let rules = deploy("SessionRules", vec![]).await;
        let args = (s.factory, s.wallet_registry, version, admin, rules);
        let release = deploy("WebWallet", args.abi_encode_params()).await;
        mined!(WalletFactory::new(s.factory, &self.owner).publish(release));
        self.owner.anvil_set_auto_mine(false).await.unwrap();
    }

    async fn mine(&self, blocks: u64) {
        for _ in 0..blocks {
            self.owner.evm_mine(None).await.unwrap();
        }
    }

    /// Past the blocks that `r` keeps done requests for, one tick: both steps of a
    /// request are dropped at once.
    async fn past_lag(&self, r: &Rel) {
        self.mine(r.config().receipt_lag_blocks).await;
        r.tick().await.unwrap();
    }

    async fn mine_at(&self, time: u64) {
        let set = self.owner.anvil_set_next_block_timestamp(time);
        set.await.unwrap();
        self.owner.evm_mine(None).await.unwrap();
    }

    /// What the sends `hashes` cost.
    async fn costs(&self, hashes: &[B256]) -> U256 {
        let mut costs = U256::ZERO;
        for hash in hashes {
            let receipt = self.owner.get_transaction_receipt(*hash).await;
            costs += gas_cost(&receipt.unwrap().unwrap());
        }
        costs
    }
}

/// One signature unlinks an account, and another raises the threshold: the relayer sends
/// each batch and then its operation, one transaction each, and the refund of the batch
/// pays for both. The identity owes nothing.
#[tokio::test]
async fn one_signature_unlinks_and_one_raises_the_threshold() {
    let (o, path, r) = Onboarding::live("root-one-signature").await;
    let github =
        libid_contracts::platform_verifier::PlatformVerifier::GitHub.platform_id();
    let artifacts = Artifacts::embedded();
    let fee = U256::from(LINK_FEE);
    o.owner.anvil_set_auto_mine(true).await.unwrap();
    let paid = deploy_stub_platform_verifier(&o.owner, &artifacts, github, fee, None);
    let paid = paid.await.unwrap();
    let verifiers = CeremonyProofVerifier::new(o.stack.proof_verifier, &o.owner);
    mined!(verifiers.setVerifier(github, 2, paid));
    let node = B256::repeat_byte(0x61);
    let stub = StubPlatformVerifier::new(paid, &o.owner);
    mined!(stub.setNodes(node, B256::repeat_byte(0x62)));
    let account = keccak256((github, node).abi_encode());
    let link = |n: u8| {
        let none = Bytes::new();
        let link = stub_payload(&StubPayload {
            ceremonyVersion: 1,
            operationDomain: LINK_IDENTITY_DOMAIN,
            authorizationNonce: B256::repeat_byte(n),
            transactionData: transaction_data(
                o.chain_id,
                o.wallet,
                o.wallet,
                &none,
                &admin(),
            ),
        });
        let link = IWebWallet::linkIdentityCall::new((github, 2, link, admin()));
        call(o.wallet, o.value, link.abi_encode())
    };
    o.set_balance(o.wallet, U256::from(CLAIMED)).await;
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    o.aside(vec![link(3)]).await;
    let (mut hashes, start) = (vec![], o.relayer_nonce().await);

    let unlink = o.queueing(IWebWallet::unlinkCall::new((account,)));
    let id = o.relayed(&r, vec![unlink]).await;
    assert!(matches!(
        r.status(id).await.unwrap().root,
        Some(Root::Waiting)
    ));
    let done = o.settled(&r, id, included).await;
    assert!(
        !o.at().isLinked(account).call().await.unwrap(),
        "still linked"
    );
    hashes.extend(r.status(id).await.unwrap().tx_hashes);
    hashes.extend(done.tx_hashes);

    // Two platforms' admin sessions, without which the wallet takes no threshold of 2.
    let second = key_of(&PrivateKeySigner::random());
    let add = IWebWallet::addSessionCall::new((account, second, admin()));
    let add = call(o.wallet, U256::ZERO, add.abi_encode());
    o.aside(vec![link(4)]).await;
    o.aside(vec![add]).await;
    o.past_lag(&r).await;
    let raise = o.queueing(IWebWallet::setThresholdCall::new((2,)));
    let id = o.relayed(&r, vec![raise]).await;
    let done = o.settled(&r, id, included).await;
    assert_eq!(o.at().threshold().call().await.unwrap(), 2);
    hashes.extend(r.status(id).await.unwrap().tx_hashes);
    hashes.extend(done.tx_hashes);

    r.tick().await.unwrap(); // charges the last
    assert_eq!(o.relayer_nonce().await, start + 4, "not one send a step");
    let stats = relayer::stats::stats(&path).unwrap();
    let repaid = U256::from(CLAIMED / 100) * U256::from(2);
    assert_eq!(
        (stats.spent, stats.repaid),
        (o.costs(&hashes).await, repaid)
    );
    assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));
}

/// The two operations that leave a wallet nothing to sign with, or on other code, run in a
/// second step too: the last admin session's revoke, and a move to the latest release.
#[tokio::test]
async fn the_last_admin_goes_and_a_wallet_moves_release_in_a_second_step() {
    let (o, path, r) = Onboarding::live("root-revoke").await;
    let revoke = IWebWallet::revokeSessionCall::new((key_of(&o.k),));
    let id = o.relayed(&r, vec![o.queueing(revoke)]).await;
    o.settled(&r, id, included).await;
    let session = o.at().sessionOf(key_of(&o.k)).call().await.unwrap();
    assert_eq!((session.identity, debts(&path)), (B256::ZERO, U256::ZERO));

    let (o, path, r) = Onboarding::live("root-bump").await;
    o.publish(2).await;
    let bump = IWebWallet::bumpCall::new((0,)); // the latest
    let id = o.relayed(&r, vec![o.queueing(bump)]).await;
    o.settled(&r, id, included).await;
    let version = o.at().VERSION().call().await.unwrap();
    assert_eq!((version, debts(&path)), (2, U256::ZERO));
}

/// A quote names the second step's gas and its minimum refund pays for it. A relay needs
/// a refund for both steps, whatever the batch alone costs.
#[tokio::test]
async fn a_refund_too_small_for_both_steps_is_refused() {
    let (o, _, r) = Onboarding::live("root-refund").await;
    let pays = U256::from(CLAIMED / 100);
    let (q, request) = o.signed(&r, o.delaying(5), pays).await;
    assert_eq!(q.root_gas, ROOT_GAS);
    let gas = U256::from(request.gas_limit + ROOT_GAS);
    assert_eq!(
        q.min_refund,
        gas * U256::from(q.max_fee_per_gas) + q.l1_fee_bound
    );
    let head = o.owner.get_block_by_number(Default::default()).await;
    let base = head.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    let floor = relayer::config::Eip1559::L1.grow(base.into(), 5);
    let least = gas * U256::from(floor);
    let paying = async |pays| {
        let calls = [o.delaying(5), vec![o.repay(pays)]].concat();
        let b = Batch(calls, U256::ZERO, vec![&o.k], None);
        let data = o.authorize(&b, Some(&q.call_gas)).await;
        r.relay(&o.request_at(&data, request.gas_limit).await).await
    };
    let low = paying(least - U256::ONE).await;
    let named =
        matches!(low, Err(Refusal::RefundTooLow { required, .. }) if required == least);
    assert!(named, "{low:?}, {least} required");
    let id = paying(least).await.unwrap();
    o.settled(&r, id, included).await;
    assert_eq!(o.delay().await, 5);
}

/// An operation that another account executes, or that the wallet cancels, before the
/// second step is not sent: the step fails unsent and the identity owes nothing. Its next
/// batch gets a second step of its own.
#[tokio::test]
async fn an_operation_gone_before_its_second_step_is_not_sent() {
    for cancelled in [false, true] {
        let (o, path, r) = Onboarding::live("root-gone").await;
        let start = o.relayer_nonce().await;
        let id = o.relayed(&r, o.delaying(5)).await;
        o.first_step(&r, id).await;
        let op = IWebWallet::setRootDelayCall::new((5,));
        if cancelled {
            let gone = IWebWallet::cancelRootCall::new((keccak256(op.abi_encode()),));
            o.aside(vec![call(o.wallet, U256::ZERO, gone.abi_encode())])
                .await;
        } else {
            o.executed_aside(op).await;
        }
        let failed = |s: &Status| matches!(s, Status::Failed(_));
        let gone = o.settled(&r, id, failed).await;
        assert!(gone.tx_hashes.is_empty(), "{gone:?}");
        let Status::Failed(why) = &gone.status else {
            unreachable!()
        };
        assert!(reverted(why, "RootOperationUnknown"), "{why:?}");
        assert_eq!(o.relayer_nonce().await, start + 1, "sent");
        assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));

        o.past_lag(&r).await;
        let id = o.relayed(&r, o.delaying(6)).await;
        assert!(matches!(
            r.status(id).await.unwrap().root,
            Some(Root::Waiting)
        ));
        o.mine_at(o.now().await + 1).await;
        let done = o.settled(&r, id, included).await;
        assert_eq!((done.tx_hashes.len(), o.delay().await), (1, 6));
    }
}

/// A second step that another account's copy beats in its block reverts: its gas is what
/// the refund kept for it, so the identity owes nothing and failed no repay.
#[tokio::test]
async fn a_second_step_that_reverts_costs_its_identity_nothing() {
    let (o, path, r) = Onboarding::live("root-reverts").await;
    let id = o.relayed(&r, o.delaying(5)).await;
    o.first_step(&r, id).await;
    o.mine(1).await;
    r.tick().await.unwrap();
    let report = second(r.status(id).await.unwrap());
    assert!(matches!(report.status, Status::Sent), "{report:?}");
    let op = IWebWallet::setRootDelayCall::new((5,)).abi_encode();
    let ahead = 100_000_000_000;
    let wallet = o.at();
    let copy = wallet.executeRoot(keccak256(op)).gas(200_000);
    let copy = copy.max_fee_per_gas(ahead).max_priority_fee_per_gas(ahead);
    o.mined(copy.send().await.unwrap()).await;
    let lost = |s: &Status| matches!(s, Status::Included { reverted: true, .. });
    let done = o.settled(&r, id, lost).await;
    let mut hashes = r.status(id).await.unwrap().tx_hashes;
    hashes.extend(done.tx_hashes);
    let stats = relayer::stats::stats(&path).unwrap();
    assert_eq!(stats.spent, o.costs(&hashes).await);
    assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));
}

/// An operation that needs more gas than a second step has fails at once, unsent: here
/// the revoke of a key of 500 bytes.
#[tokio::test]
async fn an_operation_over_the_steps_gas_fails_at_once() {
    let (o, path, r) = Onboarding::live("root-over-gas").await;
    let identity = o
        .at()
        .sessionOf(key_of(&o.k))
        .call()
        .await
        .unwrap()
        .identity;
    let long = Bytes::from(vec![0xa5; 500]);
    let add = IWebWallet::addSessionCall::new((identity, long.clone(), admin()));
    o.aside(vec![call(o.wallet, U256::ZERO, add.abi_encode())])
        .await;
    let start = o.relayer_nonce().await;
    let revoke = IWebWallet::revokeSessionCall::new((long,));
    let id = o.relayed(&r, vec![o.queueing(revoke.clone())]).await;
    o.first_step(&r, id).await;
    o.mine(1).await;
    r.tick().await.unwrap();
    let step = second(r.status(id).await.unwrap());
    assert!(matches!(step.status, Status::Failed(_)), "{step:?}");
    assert_eq!(o.relayer_nonce().await, start + 1, "sent");
    o.executed_aside(revoke).await; // at a limit of its own
    assert_eq!(debts(&path), U256::ZERO);
}

/// A batch that another account copies and lands first leaves its operation to the
/// wallet's owner: the relayer's own send reverts, so it logs none. The copy paid the
/// refund, so the identity owes nothing.
#[tokio::test]
async fn a_copied_batch_gets_no_second_step() {
    let (o, path, r) = Onboarding::live("root-copied").await;
    let id = o.relayed(&r, o.delaying(5)).await;
    r.tick().await.unwrap();
    let start = o.relayer_nonce().await;
    let sent = o.tx(r.status(id).await.unwrap().tx_hashes[0]).await;
    let ahead = 100_000_000_000;
    let copy = TransactionRequest::default()
        .with_from(o._anvil.addresses()[0])
        .with_to(o.wallet)
        .with_input(sent.inner.input().clone())
        .with_gas_limit(1_000_000)
        .with_max_fee_per_gas(ahead)
        .with_max_priority_fee_per_gas(ahead);
    let copy = o.owner.send_transaction(copy).await.unwrap();
    o.mined(copy).await;
    for _ in 0..3 {
        r.tick().await.unwrap();
        o.mine(1).await;
    }
    let report = r.status(id).await.unwrap();
    let lost = matches!(report.status, Status::Included { reverted: true, .. });
    assert!(
        lost && matches!(report.root, Some(Root::Skipped)),
        "{report:?}"
    );
    assert_eq!((o.delay().await, debts(&path)), (0, U256::ZERO));
    assert_eq!(o.relayer_nonce().await, start + 1);
}

/// A batch that lands without its refund gets no second step, though it logs an operation
/// queued, and its identity owes what it cost.
#[tokio::test]
async fn a_batch_that_does_not_repay_gets_no_second_step() {
    let (o, path, r) = Onboarding::live("root-unpaid").await;
    let start = o.relayer_nonce().await;
    let id = o.relayed(&r, o.delaying(5)).await;
    r.tick().await.unwrap();
    // Logs `RootQueued(0, 0, block.timestamp, "")` and stops.
    let queued = <IWebWallet::RootQueued as alloy::sol_types::SolEvent>::SIGNATURE_HASH;
    let code = format!("4260205260606040525f7f{queued:x}60805fa200");
    o.set_code(o.wallet, &code).await;
    o.mine(1).await;
    for _ in 0..3 {
        r.tick().await.unwrap();
        o.mine(1).await;
    }
    let report = r.status(id).await.unwrap();
    assert!(matches!(report.root, Some(Root::Skipped)), "{report:?}");
    assert!(included(&report.status), "{report:?}");
    assert_eq!(o.relayer_nonce().await, start + 1);
    assert_eq!(debts(&path), o.costs(&report.tx_hashes).await);
}

/// A relayer restarted between the steps sends the second one once: when it stopped
/// before it read the batch's receipt, with the step queued, with it sent and then lost
/// by the node, and with it queued but the batch not recorded as landed.
#[tokio::test]
async fn a_restart_between_the_steps_sends_the_second_once() {
    for stop in 0..4 {
        let (o, path, r) = Onboarding::live("root-restart").await;
        let start = o.relayer_nonce().await;
        let id = o.relayed(&r, o.delaying(5)).await;
        let mut sent = None;
        if stop == 0 {
            r.tick().await.unwrap();
            o.mine(1).await;
        } else {
            o.first_step(&r, id).await;
        }
        if stop == 2 {
            o.mine(1).await;
            r.tick().await.unwrap();
            sent = Some(second(r.status(id).await.unwrap()).tx_hashes[0]);
            o.owner.anvil_drop_transaction(sent.unwrap()).await.unwrap();
        }
        drop(r);
        if stop == 3 {
            unrecorded(&path);
        }
        let r = o.restart(&path).await.unwrap();
        let done = o.settled(&r, id, included).await;
        assert_eq!(done.tx_hashes.len(), 1, "stopped at {stop}: {done:?}");
        assert!(sent.is_none_or(|s| done.tx_hashes == [s]), "another send");
        assert_eq!((o.delay().await, debts(&path)), (5, U256::ZERO));
        assert_eq!(o.relayer_nonce().await, start + 2, "stopped at {stop}");
    }
}

/// A delay of `max_root_delay` is waited out: no other identity's batch waits for it, and
/// the wallet's next one is busy with the batch's id until both steps are done. A longer
/// delay, or two operations in one batch, leaves the second step to the wallet's owner:
/// it is not quoted, and the relayer sends the batch alone.
#[tokio::test]
async fn only_one_operation_with_a_short_delay_gets_a_second_step() {
    let lag = |c: &mut Config| c.receipt_lag_blocks = 2;
    let (mut o, _, r) = Onboarding::live_with("root-delay", lag).await;
    let most = r.config().max_root_delay.as_secs() as u32;
    let id = o.relayed(&r, o.delaying(most)).await;
    o.settled(&r, id, included).await;
    o.past_lag(&r).await;

    let id = o.relayed(&r, o.delaying(most + 1)).await;
    o.first_step(&r, id).await;
    let ready_at = o.now().await + u64::from(most);
    let (wallet, k, create) = (o.wallet, o.k.clone(), o.create);
    o.other_identity(1).await;
    let other = r
        .relay(&o.request_for(&o.onboarding()).await)
        .await
        .unwrap();
    o.settle(&r, other, included).await;
    (o.wallet, o.k, o.create) = (wallet, k, create);
    o.mine(2).await;
    o.mine_at(ready_at - 1).await;
    r.tick().await.unwrap();
    let report = second(r.status(id).await.unwrap());
    assert!(matches!(report.status, Status::Queued), "{report:?}");
    let (_, next) = o.signed(&r, o.delaying(0), U256::from(CLAIMED / 100)).await;
    let busy = r.relay(&next).await;
    let named = matches!(busy, Err(Refusal::IdentityBusy { id: held }) if held == id);
    assert!(named, "{busy:?}");
    o.mine_at(ready_at).await;
    r.tick().await.unwrap();
    let report = second(r.status(id).await.unwrap());
    assert!(matches!(report.status, Status::Sent), "{report:?}");
    o.settled(&r, id, included).await;
    assert_eq!(o.delay().await, most + 1);
    o.past_lag(&r).await;
    assert!(r.status(id).await.is_err(), "kept past its second step");

    let alone = async |calls: Vec<Execution>| {
        let start = o.relayer_nonce().await;
        let pays = U256::from(CLAIMED / 100);
        let (q, request) = o.signed(&r, calls, pays).await;
        assert_eq!(q.root_gas, 0);
        let id = r.relay(&request).await.unwrap();
        o.first_step(&r, id).await;
        o.mine_at(o.now().await + u64::from(most) + 1).await;
        r.tick().await.unwrap();
        o.mine(1).await;
        let report = r.status(id).await.unwrap();
        assert!(report.root.is_none(), "{report:?}");
        assert_eq!(o.relayer_nonce().await, start + 1);
        o.past_lag(&r).await;
    };
    alone(o.delaying(0)).await;
    assert_eq!(o.delay().await, most + 1, "executed after a long delay");
    o.executed_aside(IWebWallet::setRootDelayCall::new((0,)))
        .await;
    assert_eq!(o.delay().await, 0);
    alone([o.delaying(3), o.delaying(4)].concat()).await;
    assert_eq!(o.delay().await, 0, "one of two executed");
}

/// A new wallet's first batch may queue an operation: it has no delay of its own yet. A
/// step that is ready goes before the batches queued earlier.
#[tokio::test]
async fn a_second_step_goes_before_the_queue_and_after_an_onboarding() {
    let mut o = Onboarding::new(true).await;
    let r = o.start(&db("root-queue")).await.unwrap();
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    let calls = [o.onboarding(), o.delaying(5)].concat();
    let id = r.relay(&o.request_for(&calls).await).await.unwrap();
    let wallet = o.wallet;
    r.tick().await.unwrap();
    let mut others = vec![];
    for n in 1..=2 {
        o.other_identity(n).await;
        let request = o.request_for(&o.onboarding()).await;
        others.push(r.relay(&request).await.unwrap());
    }
    o.first_step(&r, id).await; // and sends the first of the others
    o.mine(1).await;
    r.tick().await.unwrap();
    assert!(included(&r.status(others[0]).await.unwrap().status));
    let step = second(r.status(id).await.unwrap()).status;
    let last = r.status(others[1]).await.unwrap().status;
    let first = matches!((&step, &last), (Status::Sent, Status::Queued));
    assert!(first, "{step:?}, {last:?}");
    o.settled(&r, id, included).await;
    o.wallet = wallet;
    assert_eq!(o.delay().await, 5);
}

/// A root delay that grows between a batch's check and its landing leaves its operation
/// to the wallet's owner: the step is skipped, and holds no later batch.
#[tokio::test]
async fn a_delay_that_grew_skips_the_second_step() {
    let (o, _, r) = Onboarding::live("root-grew").await;
    o.aside(o.delaying(600)).await;
    let id = o.relayed(&r, o.delaying(5)).await;
    o.executed_aside(IWebWallet::setRootDelayCall::new((600,)))
        .await;
    o.first_step(&r, id).await;
    let root = r.status(id).await.unwrap().root;
    assert!(matches!(root, Some(Root::Skipped)), "{root:?}");
    o.past_lag(&r).await;
    o.relayed(&r, o.delaying(0)).await;
}

/// A reorg that lands the batch again, later, may change the operation it queues, here a
/// move to a release published meanwhile: its queued second step becomes the new one's.
#[tokio::test]
async fn a_batch_landed_again_moves_its_second_step() {
    let (o, path, r) = Onboarding::live("root-reorg").await;
    o.publish(2).await;
    let start = o.relayer_nonce().await;
    let bump = IWebWallet::bumpCall::new((0,)); // the latest
    let id = o.relayed(&r, vec![o.queueing(bump)]).await;
    r.tick().await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    o.mine(1).await;
    r.tick().await.unwrap();
    let queued = second(r.status(id).await.unwrap()).status;
    assert!(matches!(queued, Status::Queued), "{queued:?}");
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_drop_all_transactions().await.unwrap();
    o.publish(3).await;
    r.tick().await.unwrap();
    o.mine_at(o.now().await + 4).await;
    r.tick().await.unwrap();
    let queued = second(r.status(id).await.unwrap()).status;
    let early = !matches!(queued, Status::Queued);
    assert!(!early, "sent too early: {queued:?}");
    let done = o.settled(&r, id, included).await;
    let version = o.at().VERSION().call().await.unwrap();
    assert_eq!((done.tx_hashes.len(), version), (1, 3));
    assert_eq!(o.relayer_nonce().await, start + 2);
    assert_eq!(debts(&path), U256::ZERO);
}

/// A reorg that removes both steps, lost by the node too: the batch lands again, and the
/// second step, which does not run without it, is cancelled. Mined in one block with
/// that cancel, the batch still counts as paid.
#[tokio::test]
async fn a_reorg_of_both_steps_leaves_no_debt() {
    let (o, path, r) = Onboarding::live("root-reorg-both").await;
    let id = o.relayed(&r, o.delaying(5)).await;
    r.tick().await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    o.settled(&r, id, included).await;
    r.tick().await.unwrap();
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_drop_all_transactions().await.unwrap();
    let cancelled = |s: &Status| matches!(s, Status::Cancelled);
    o.settled(&r, id, cancelled).await;
    let status = r.status(id).await.unwrap().status;
    assert!(included(&status), "{status:?}");
    assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));
}

/// A reorg after which the batch reverts, also when no landing of it was recorded, is
/// cancelled, or has a refund that does not read: its queued second step is not sent, though the wallet has its operation.
#[tokio::test]
async fn a_queued_step_goes_with_its_batchs_refund() {
    for end in ["reverted", "unrecorded", "cancelled", "unread"] {
        let (o, path, r) = Onboarding::live("root-reorg-unpaid").await;
        let start = o.relayer_nonce().await;
        let code = o.owner.get_code_at(o.wallet).await.unwrap();
        let id = o.relayed(&r, o.delaying(5)).await;
        let unpinned = o.owner.anvil_snapshot().await.unwrap();
        o.mine(1).await;
        r.tick().await.unwrap();
        let unmined = o.owner.anvil_snapshot().await.unwrap();
        o.mine(1).await;
        r.tick().await.unwrap();
        let queued = second(r.status(id).await.unwrap()).status;
        assert!(matches!(queued, Status::Queued), "{queued:?}");

        let to = if end == "unread" { unpinned } else { unmined };
        assert!(o.owner.anvil_revert(to).await.unwrap());
        o.owner.anvil_drop_all_transactions().await.unwrap();
        if end == "cancelled" {
            o.set_code(o.wallet, "5f5ffd").await; // reverts
        }
        if end == "unrecorded" {
            let batch = unrecorded(&path);
            let _ = o.owner.send_raw_transaction(&batch).await.unwrap();
        } else {
            r.tick().await.unwrap();
        }
        if matches!(end, "reverted" | "unrecorded") {
            o.set_code(o.wallet, "5f5ffd").await;
        }
        o.mine_at(o.now().await + 10).await;
        if end != "unread" {
            o.owner.anvil_set_code(o.wallet, code).await.unwrap();
            o.aside(o.delaying(5)).await; // the same operation
            o.mine(1).await;
        }
        r.tick().await.unwrap();
        let report = r.status(id).await.unwrap();
        let as_told = match (end, &report.status, &report.root) {
            ("cancelled", Status::Cancelled, Some(Root::Skipped)) => true,
            ("unread", status, Some(Root::Waiting)) => included(status),
            (_, Status::Included { reverted, .. }, Some(Root::Skipped)) => *reverted,
            _ => false,
        };
        assert!(as_told, "{end}: {report:?}");

        for _ in 0..3 {
            o.mine_at(o.now().await + 15).await; // the pause of one put off
            r.tick().await.unwrap();
        }
        assert_eq!(o.relayer_nonce().await, start + 1, "{end}: a step was sent");
        let owed = match end {
            "reverted" | "unrecorded" => o.costs(&report.tx_hashes).await,
            _ => U256::ZERO,
        };
        assert_eq!(debts(&path), owed, "{end}");
    }
}

/// A reorg that removes the second step alone, lost by the node too: the same
/// transaction is sent again and charged once, and its batch stays included.
#[tokio::test]
async fn a_second_step_a_reorg_removed_is_sent_again() {
    let (o, path, r) = Onboarding::live("root-reorg-step").await;
    let start = o.relayer_nonce().await;
    let id = o.relayed(&r, o.delaying(5)).await;
    o.first_step(&r, id).await;
    o.mine(1).await;
    r.tick().await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let first = o.settled(&r, id, included).await;
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    o.owner.anvil_drop_all_transactions().await.unwrap();
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let (batch, mut sent) = (included(&report.status), report.tx_hashes.clone());
    let step = second(report).status;
    assert!(batch && matches!(step, Status::Sent), "{step:?}");
    let again = o.settled(&r, id, included).await;
    assert_eq!(again.tx_hashes, first.tx_hashes);
    assert_eq!(o.relayer_nonce().await, start + 2);
    assert_eq!((o.delay().await, debts(&path)), (5, U256::ZERO));
    sent.extend(again.tx_hashes);
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let spent = ledger.query_row("SELECT spent FROM ledger", [], |r| r.get(0));
    let spent = U256::from_be_slice(&spent.unwrap() as &Vec<u8>);
    assert_eq!(spent, o.costs(&sent).await);
}

/// The refund's fee cap is the second step's too, whatever the base fee does meanwhile:
/// the quoted refund still sends it at three times the base fee. The least one that is
/// relayed waits for the fee to fall, behind no other batch, for ten minutes at most.
/// Not sent, it leaves no debt.
#[tokio::test]
async fn a_second_step_waits_for_a_base_fee_that_rose() {
    for (quoted, falls) in [(true, false), (false, true), (false, false)] {
        let (mut o, path, r) = Onboarding::live("root-base-fee").await;
        let (q, low) = o.signed(&r, o.delaying(5), U256::from(1)).await;
        let Err(Refusal::RefundTooLow { required, .. }) = r.relay(&low).await else {
            panic!("a refund of 1 wei relayed")
        };
        let pays = if quoted { q.min_refund } else { required };
        let (_, request) = o.signed(&r, o.delaying(5), pays).await;
        let id = r.relay(&request).await.unwrap();
        o.first_step(&r, id).await;
        let landed = o.now().await;
        let head = o.owner.get_block_by_number(Default::default()).await;
        let base = u128::from(head.unwrap().unwrap().header.base_fee_per_gas.unwrap());
        let mined = async |o: &Onboarding, fee: u128, at: u64| {
            let set = o.owner.anvil_set_next_block_base_fee_per_gas(fee);
            set.await.unwrap();
            o.mine_at(at).await;
        };
        let step = async || second(r.status(id).await.unwrap()).status;
        mined(&o, base * 3, landed + 1).await;
        r.tick().await.unwrap();
        if quoted {
            assert!(matches!(step().await, Status::Sent));
            continue;
        }
        assert!(matches!(step().await, Status::Queued), "{:?}", step().await);
        let wallet = o.wallet;
        o.other_identity(1).await;
        let other = r.relay(&o.request_for(&o.onboarding()).await).await;
        r.tick().await.unwrap();
        let other = r.status(other.unwrap()).await.unwrap().status;
        assert!(matches!(other, Status::Sent), "held: {other:?}");
        o.wallet = wallet;
        mined(&o, base * 3, landed + 2).await;
        r.tick().await.unwrap();
        mined(&o, base * 3, landed + 599).await;
        r.tick().await.unwrap();
        assert!(matches!(step().await, Status::Queued), "{:?}", step().await);
        if falls {
            mined(&o, base, landed + 600).await;
            o.settled(&r, id, included).await;
            assert_eq!(o.delay().await, 5);
        } else {
            mined(&o, base * 3, landed + 601).await;
            r.tick().await.unwrap();
            let low =
                matches!(step().await, Status::Failed(Refusal::RefundTooLow { .. }));
            assert!(low, "{:?}", step().await);
        }
        assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));
    }
}

/// An operation queued again meanwhile is ready later than its batch said: the second
/// step is put off for 15 s, and executes it then. Once it is sent, its identity is busy.
#[tokio::test]
async fn an_operation_not_ready_on_chain_is_waited_for() {
    let lag = |c: &mut Config| c.receipt_lag_blocks = 2;
    let (o, path, r) = Onboarding::live_with("root-not-ready", lag).await;
    o.aside(o.delaying(8)).await;
    o.executed_aside(IWebWallet::setRootDelayCall::new((8,)))
        .await;
    let id = o.relayed(&r, o.delaying(5)).await;
    o.first_step(&r, id).await;
    let ready_at = o.now().await + 8;
    o.queued_again().await;
    let mut steps = vec![];
    for at in [ready_at, ready_at + 14, ready_at + 15] {
        o.mine_at(at).await;
        r.tick().await.unwrap();
        steps.push(second(r.status(id).await.unwrap()).status);
    }
    let waited = matches!(steps[..], [Status::Queued, Status::Queued, Status::Sent]);
    assert!(waited, "{steps:?}");
    let (_, next) = o.signed(&r, o.delaying(6), U256::from(CLAIMED / 100)).await;
    let busy = r.relay(&next).await;
    let named = matches!(busy, Err(Refusal::IdentityBusy { id: held }) if held == id);
    assert!(named, "{busy:?}");
    let done = o.settled(&r, id, included).await;
    assert_eq!((done.tx_hashes.len(), o.delay().await), (1, 5));
    assert_eq!(debts(&path), U256::ZERO);
}

/// Steps that were put off go after the batches, however many wait: here 500, more than a
/// tick has time to try.
#[tokio::test]
async fn waiting_steps_hold_up_no_batch() {
    let (mut o, path, r) = Onboarding::live("root-many").await;
    o.put_off(&r).await;
    let ledger = rusqlite::Connection::open(&path).unwrap();
    let copies = "CREATE TEMP TABLE one AS SELECT * FROM identities WHERE step = 1; \
                  CREATE TEMP TABLE many AS WITH RECURSIVE n(i) AS \
                  (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 499) \
                  SELECT one.* FROM one, n; \
                  UPDATE many SET id = randomblob(32), id_node = randomblob(32); \
                  INSERT INTO identities SELECT * FROM many;";
    ledger.execute_batch(copies).unwrap();
    let (wallet, k) = (o.wallet, o.k.clone());
    o.other_identity(1).await;
    let batch = r.relay(&o.request_for(&o.onboarding()).await).await;
    o.wallet = wallet;
    o.k = k;
    o.mine_at(o.now().await + 15).await;
    o.queued_again().await;
    r.tick().await.unwrap();
    let status = r.status(batch.unwrap()).await.unwrap().status;
    assert!(matches!(status, Status::Sent), "{status:?}");
}

/// A second step that was put off gives way to its identity's next batch, once its own
/// batch is done, also after a restart: it is never sent. Its operation stays queued,
/// for anyone to execute, unless that batch cancels it.
#[tokio::test]
async fn a_put_off_step_gives_way_to_its_identitys_next_batch() {
    for (cancels, queues) in [(true, false), (false, true), (false, false)] {
        let (o, path, r) = Onboarding::live("root-gives-way").await;
        let id = o.put_off(&r).await;
        o.past_lag(&r).await;
        let start = o.relayer_nonce().await;
        let next = match (cancels, queues) {
            (true, _) => vec![o.cancelling(5)],
            (_, true) => o.delaying(6),
            _ => vec![],
        };
        let next = o.relayed(&r, next).await;
        drop(r);
        let r = o.restart(&path).await.unwrap();
        assert!(r.status(id).await.is_err(), "not replaced");
        o.first_step(&r, next).await;
        o.mine_at(o.now().await + 40).await;
        r.tick().await.unwrap();
        if queues {
            o.settled(&r, next, included).await;
            assert_eq!(o.delay().await, 6);
        }
        o.mine(1).await;
        let sent = o.relayer_nonce().await - start;
        assert_eq!(sent, 1 + u64::from(queues), "{cancels} {queues}");
        if !cancels {
            o.executed_aside(IWebWallet::setRootDelayCall::new((5,)))
                .await;
        }
        assert_eq!(debts(&path), U256::ZERO);
    }
}

/// A second step that its identity's next batch replaces while it is checked is not sent,
/// whether it ran or was refused, and takes no nonce.
#[tokio::test]
async fn a_step_replaced_while_it_is_checked_is_not_sent() {
    for ready in [true, false] {
        let (mut o, path, r) = Onboarding::live("root-replaced").await;
        o.put_off(&r).await;
        drop(r);
        let armed = std::sync::Arc::new(AtomicUsize::new(0));
        let replacing = Replacing(o.relayer.clone(), path.clone(), armed.clone());
        let r = unlocked(async || {
            let started = Relayer::start(replacing.clone(), o.config(), &path).await;
            started.map_err(|e| e.to_string())
        });
        let r = r.await.unwrap();
        let start = o.relayer_nonce().await;
        o.mine_at(o.now().await + 15).await;
        if !ready {
            o.queued_again().await;
        }
        armed.store(1, Ordering::Relaxed);
        r.tick().await.unwrap();
        assert_eq!(armed.load(Ordering::Relaxed), 0, "not tried");
        o.mine(1).await;
        assert_eq!(o.relayer_nonce().await, start, "sent");
        o.other_identity(1).await;
        let next = r.relay(&o.request_for(&o.onboarding()).await).await;
        o.settle(&r, next.unwrap(), included).await;
        assert_eq!(o.relayer_nonce().await, start + 1);
    }
}

/// A second step that no block takes in its inclusion window is cancelled, and not sent
/// again. Its batch stays included and the relayer bears both, so the identity owes
/// nothing; its operation stays queued, and its next batch gets a second step of its own.
#[tokio::test]
async fn a_second_step_not_mined_in_its_window_is_cancelled() {
    let (o, path, r) = Onboarding::live("root-window").await;
    let id = o.relayed(&r, o.delaying(5)).await;
    o.first_step(&r, id).await;
    let start = o.relayer_nonce().await;
    o.mine(1).await;
    r.tick().await.unwrap();
    let step = second(r.status(id).await.unwrap()).status;
    assert!(matches!(step, Status::Sent), "{step:?}");
    o.owner.anvil_drop_all_transactions().await.unwrap();
    let window = r.config().inclusion_window.as_secs();
    o.mine_at(o.now().await + window).await;
    let cancelled = |s: &Status| matches!(s, Status::Cancelled);
    let step = o.settled(&r, id, cancelled).await;
    assert_eq!(step.tx_hashes.len(), 2, "its send, then one cancel");
    assert!(included(&r.status(id).await.unwrap().status));
    o.past_lag(&r).await;
    assert_eq!((o.relayer_nonce().await, o.delay().await), (start + 1, 0));
    assert_eq!((debts(&path), failed_repays(&path)), (U256::ZERO, 0));
    let next = o.relayed(&r, o.delaying(6)).await;
    o.settled(&r, next, included).await;
    assert_eq!(o.delay().await, 6);
    o.executed_aside(IWebWallet::setRootDelayCall::new((5,)))
        .await;
}

/// An operation has no deadline: a second step that an outage held for hours is tried
/// once the relayer is back, whether it had read the batch's receipt or not, and is not
/// cancelled for its age.
#[tokio::test]
async fn a_second_step_outlives_a_long_outage() {
    for read in [false, true] {
        let (o, path, r) = Onboarding::live("root-outage").await;
        let id = o.relayed(&r, o.delaying(5)).await;
        if read {
            o.first_step(&r, id).await;
        } else {
            r.tick().await.unwrap();
            o.mine(1).await;
        }
        drop(r);
        o.mine_at(o.now().await + 7200).await;
        let r = o.restart(&path).await.unwrap();
        for _ in 0..3 {
            r.tick().await.unwrap();
        }
        let step = second(r.status(id).await.unwrap());
        assert!(matches!(step.status, Status::Sent), "read {read}: {step:?}");
        let done = o.settled(&r, id, included).await;
        assert_eq!((done.tx_hashes.len(), o.delay().await), (1, 5));
    }
}

/// A second step that fails is reported with its batch for as long as any failed request,
/// also when it fails after the batch's own blocks have passed. It holds no later batch.
#[tokio::test]
async fn a_second_step_that_fails_late_is_still_reported() {
    let lag = |c: &mut Config| c.receipt_lag_blocks = 3;
    for delay in [0, 10] {
        let (o, path, r) = Onboarding::live_with("root-late", lag).await;
        o.aside(o.delaying(delay)).await;
        o.executed_aside(IWebWallet::setRootDelayCall::new((delay,)))
            .await;
        // More than its sessions can meet: the wallet refuses it as it executes.
        let raise = o.queueing(IWebWallet::setThresholdCall::new((9,)));
        let id = o.relayed(&r, vec![raise]).await;
        let failed = |s: &Status| matches!(s, Status::Failed(Refusal::Reverted { .. }));
        o.settled(&r, id, failed).await;
        o.past_lag(&r).await;
        o.past_lag(&r).await;
        let report = r.status(id).await.unwrap();
        assert!(included(&report.status) && report.tx_hashes.len() == 1);
        assert!(failed(&second(report).status), "delay {delay}");

        let next = o.relayed(&r, o.delaying(1)).await;
        o.first_step(&r, next).await;
        assert!(r.status(id).await.is_err(), "its row is not taken");
        assert_eq!(debts(&path), U256::ZERO);
    }
}

/// A batch kept only for its failed step's report holds its identity again when a deep
/// reorg puts it back in flight, so no later batch takes the row of its nonce.
#[tokio::test]
async fn a_done_batch_back_in_flight_holds_its_identity() {
    let lag = |c: &mut Config| c.receipt_lag_blocks = 3;
    let (o, _, r) = Onboarding::live_with("root-deep", lag).await;
    let raise = o.queueing(IWebWallet::setThresholdCall::new((9,)));
    let id = o.relayed(&r, vec![raise]).await;
    r.tick().await.unwrap();
    let snapshot = o.owner.anvil_snapshot().await.unwrap();
    let failed = |s: &Status| matches!(s, Status::Failed(_));
    o.settled(&r, id, failed).await;
    o.past_lag(&r).await;
    o.past_lag(&r).await;
    assert!(o.owner.anvil_revert(snapshot).await.unwrap());
    r.tick().await.unwrap();
    let status = r.status(id).await.unwrap().status;
    assert!(matches!(status, Status::Sent), "{status:?}");
    let (_, next) = o.signed(&r, o.delaying(1), U256::from(CLAIMED / 100)).await;
    let busy = r.relay(&next).await;
    let named = matches!(busy, Err(Refusal::IdentityBusy { id: held }) if held == id);
    assert!(named, "{busy:?}");
}

/// On a chain with an L1 fee the refund covers both steps' bounds. A second step is sent
/// whatever way that fee moved since its batch, within what the refund kept for it; a
/// batch whose own L1 fee rose does not spend that.
#[tokio::test]
async fn the_l1_fee_may_move_between_the_steps() {
    // A send's cap is what its refund pays for, not M × the base fee.
    let op_stack = |c: &mut Config| {
        (c.l1_fee, c.l1_margin) = (L1Fee::OpStack, 100);
        (c.max_fee_percent, c.max_cancel_fee_percent) = (1_000, 1_100);
    };
    let l1 = 1_000_000_000_000_u64;
    let oracle = async |o: &Onboarding, wei: u64| {
        let code = format!("7f{wei:064x}5f5260205ff3");
        o.set_code(ORACLE, &code).await;
    };
    for (first, then) in [(l1, l1 / 2), (l1, l1 * 2), (l1 * 2, l1)] {
        let (o, path, r) = Onboarding::live_with("root-l1", op_stack).await;
        oracle(&o, l1).await;
        let (q, low) = o.signed(&r, o.delaying(5), U256::from(1)).await;
        assert_eq!(q.l1_fee_bound, U256::from(2 * l1));
        let Err(Refusal::RefundTooLow { required, .. }) = r.relay(&low).await else {
            panic!("a refund of 1 wei relayed")
        };
        let head = o.owner.get_block_by_number(Default::default()).await;
        let base = head.unwrap().unwrap().header.base_fee_per_gas.unwrap();
        let floor = relayer::config::Eip1559::L1.grow(base.into(), 5);
        let gas = U256::from(low.gas_limit + ROOT_GAS) * U256::from(floor);
        assert_eq!(required, gas + q.l1_fee_bound);
        let rose = first > l1;
        let pays = required * U256::from(2 - u8::from(rose));
        let (_, request) = o.signed(&r, o.delaying(5), pays).await;
        let id = r.relay(&request).await.unwrap();
        oracle(&o, first).await;
        if rose {
            r.tick().await.unwrap();
            let report = r.status(id).await.unwrap();
            let refused =
                matches!(report.status, Status::Failed(Refusal::RefundTooLow { .. }));
            assert!(refused, "{report:?}");
            assert!(matches!(report.root, Some(Root::Skipped)), "{report:?}");
            continue;
        }
        o.first_step(&r, id).await;
        oracle(&o, then).await;
        let done = o.settled(&r, id, included).await;
        assert_eq!((done.tx_hashes.len(), o.delay().await), (1, 5));
        assert_eq!(debts(&path), U256::ZERO);
    }
}
