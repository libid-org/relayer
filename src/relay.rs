//! The sender: one SQLite row per genesis identity, holding its request, its signed
//! send and cancels, and what it cost and repaid; sent one at a time by the one writer
//! of the key's nonces, each at a pinned block, watched to a receipt, and cancelled
//! when its inclusion window ends. A charged row goes `receipt_lag_blocks` after its
//! receipt. Each charge is booked in the ledger and, unless it is an unpaid cancel or
//! the relayer cannot tell what landed, in its identity's debt, which the identity
//! repays before it is sponsored again.

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
    },
    fmt,
    path::Path,
    sync::{
        atomic::{
            AtomicBool,
            Ordering::Relaxed,
        },
        Mutex,
        PoisonError,
    },
    time::Duration,
};

use alloy::{
    consensus::{
        Transaction,
        TxEnvelope,
    },
    eips::{
        BlockId,
        Decodable2718,
        Encodable2718,
    },
    network::{
        AnyTransactionReceipt,
        ReceiptResponse,
        TransactionBuilder,
    },
    primitives::{
        keccak256,
        B256,
        U256,
    },
    providers::Provider,
    rpc::types::TransactionRequest,
    sol_types::SolValue,
};
use libid_limits::ClientKey;
use tokio::time::Instant;

use crate::{
    check::{
        decode,
        node,
        outer,
        refusal,
        rerun,
        vouched,
        Refusal,
        Request,
    },
    config::Config,
    gas::{
        self,
        Head,
        OperatorFee,
    },
    ledger::{
        Attempt,
        Charge,
        InFlight,
        Ledger,
        Queued,
        Refund,
        Sent,
        State,
    },
    node_error::{
        deterministic,
        pool_refused,
        words,
    },
    quote::{
        Draft,
        Quote,
    },
};

pub use crate::{
    ledger::{
        Report,
        Status,
    },
    Error,
};

/// An [`Error`] a caller may tell apart.
#[derive(Debug)]
pub enum Stop {
    /// No request has the id.
    Unknown,
    /// A tick found the balance below `min_balance`, and sending paused.
    LowBalance(String),
    /// A tick found the OP-stack operator fee on, and sending paused.
    OperatorFee(String),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "no such request",
            Self::LowBalance(why) | Self::OperatorFee(why) => why,
        })
    }
}

impl std::error::Error for Stop {}

/// The fee-history percentile a cancel's tip is read at.
const CANCEL_PERCENTILE: f64 = 90.0;

/// How long a tick goes on sending the queue once a send in it failed; the rest wait
/// for the next tick.
const FAILING_TICK: Duration = Duration::from_secs(5);

/// What a tick leaves for the next, behind the lock that runs one tick at a time.
#[derive(Default)]
struct Ticking {
    /// Node errors on a queued request's run.
    send: Strikes,
    /// Receipts of a request that did not parse.
    receipt: Strikes,
    /// Our nonces mined with no receipt of ours, and the block each was first seen at.
    missing: BTreeMap<u64, u64>,
    /// The block time a send in flight at start, or one a reorg removed, was first
    /// watched at, while it stays in flight: its window begins there.
    since: BTreeMap<B256, u64>,
    /// The block each uncharged receipt's balances first failed to read at.
    unread: BTreeMap<B256, u64>,
}

/// Each request's ticks in a row with an error.
#[derive(Default)]
struct Strikes(BTreeMap<B256, u32>);

impl Strikes {
    /// Count a tick with an error on `id`: its ticks in a row.
    fn strike(&mut self, id: B256) -> u32 {
        let n = self.0.entry(id).or_default();
        *n += 1;
        *n
    }

    fn clear(&mut self, id: B256) {
        self.0.remove(&id);
    }
}

/// The relayer of one chain and one key, the only writer of the key's nonces
/// while it holds the lock on its database.
pub struct Relayer<P> {
    pub(crate) provider: P,
    config: Config,
    ledger: Ledger,
    /// The sends in flight at start, by their hash: sent again until their deadline.
    resumed: BTreeSet<B256>,
    paused: AtomicBool,
    /// The balance at the last pinned block is below `min_balance`.
    low: AtomicBool,
    /// One of our nonces mined with no receipt of ours `receipt_lag_blocks` later.
    unexplained: AtomicBool,
    /// The OP-stack operator fee was on at the last read.
    operator_fee: AtomicBool,
    /// The balance at the last pinned block.
    balance: Mutex<Option<U256>>,
    ticking: tokio::sync::Mutex<Ticking>,
}

impl<P: Provider> Relayer<P> {
    /// Lock and open `db`, and check its schema version and that the stored sends
    /// explain the key's mined nonce; a fresh database starts at it. `provider` signs
    /// with the relayer's key.
    pub async fn start(provider: P, config: Config, db: &Path) -> Result<Self, Error> {
        config.validate()?;
        let ledger = Ledger::open(db, &config)?;
        let mined = provider.get_transaction_count(config.relayer).latest();
        let mined = mined.await?;
        let next = ledger.start_at(mined)?;
        explained(&provider, &ledger, mined, next).await?;
        let resumed = ledger.sends_in_flight(mined)?;
        let growth = gas::window_growth(&provider, &config)
            .await
            .map_err(refused)?;
        let m = config.max_fee_percent;
        if m < growth {
            let under = format!("max_fee_percent {m} is under the {growth}% fee growth");
            tracing::warn!(
                "{under} over inclusion_window; sends cap at that growth: raise it"
            );
        }
        Ok(Self {
            provider,
            config,
            ledger,
            resumed,
            paused: AtomicBool::new(false),
            low: AtomicBool::new(false),
            unexplained: AtomicBool::new(false),
            operator_fee: AtomicBool::new(false),
            balance: Mutex::new(None),
            ticking: Default::default(),
        })
    }

    /// [`Self::submit`]'s id, from no known client.
    pub async fn relay(&self, request: &Request) -> Result<B256, Refusal> {
        self.submit(request, None).await.map(|(id, _)| id)
    }

    /// `draft` quoted with its identity's terms.
    pub async fn quote(&self, draft: &Draft) -> Result<Quote, Refusal> {
        let terms = |identity| self.ledger.terms(identity);
        draft.quote_with(&self.provider, &self.config, terms).await
    }

    /// Check `request` and queue it under its id while sending is not paused, from
    /// `client` when known: its id and status. The same request again returns its id
    /// and stored status unchecked; one that failed is queued again under it.
    pub(crate) async fn submit(
        &self,
        request: &Request,
        client: Option<ClientKey>,
    ) -> Result<(B256, State), Refusal> {
        let (message, ..) = decode(&request.data).ok_or(Refusal::NoncanonicalData)?;
        let (p, c, wallet) = (&self.provider, &self.config, request.wallet);
        let call = outer(c, wallet, request.create, &request.data, message.value);
        let id = request_id(c.chain_id, &call, message.value);
        if let Some(state) = self.ledger.stored(id)? {
            return Ok((id, state));
        }
        if self.paused() {
            return Err(Refusal::Paused);
        }
        let terms = |identity| self.ledger.terms(identity);
        let checked = request.check_with(p, c, terms).await?;
        Ok((id, self.ledger.queue(id, &checked, client)?))
    }

    /// `id`'s status and its transactions.
    pub async fn status(&self, id: B256) -> Result<Report, Error> {
        Ok(self.ledger.report(id)?.ok_or(Stop::Unknown)?)
    }

    /// Whether sending paused: a foreign nonce, a balance below `min_balance`, a first
    /// send refused for a pending transaction of the key, our nonce mined with no
    /// receipt of ours for `receipt_lag_blocks`, the key's nonce behind the ledger's with
    /// none of ours in flight, or an OP-stack operator fee.
    pub fn paused(&self) -> bool {
        let (low, unexplained) = (self.low.load(Relaxed), self.unexplained.load(Relaxed));
        let fee = self.operator_fee.load(Relaxed);
        self.paused.load(Relaxed) || low || unexplained || fee
    }

    /// The configuration it runs with.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The key's balance at the last tick's pinned block.
    pub(crate) fn balance(&self) -> Option<U256> {
        *self.balance.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The identities' losses not yet repaid.
    pub fn debt(&self) -> Result<U256, Error> {
        self.ledger.debt()
    }

    /// How long the oldest queued or sent request has stood so, in seconds.
    pub fn oldest_in_flight(&self) -> Result<Option<u64>, Error> {
        self.ledger.oldest_in_flight()
    }

    /// [`Self::step`] within `tick_timeout`. Past it the tick is dropped where it
    /// stands: each send is committed before its broadcast, so the next tick resumes it.
    pub async fn tick(&self) -> Result<(), Error> {
        let limit = self.config.tick_timeout;
        let step = tokio::time::timeout(limit, self.step()).await;
        step.map_err(|_| format!("a tick ran over tick_timeout {limit:?}: dropped"))?
    }

    /// Resolve or rebroadcast each request in flight, read again each landed one left
    /// uncharged, in flight again when its receipt is gone, drop the rows that are done,
    /// then send the oldest queued one when none is in flight and the key's count at the
    /// pinned block is the stored next nonce, and after a failed one the next at a head
    /// read again, until the tick has run [`FAILING_TICK`]. Above it a foreign nonce
    /// pauses sending; below it ours is unmined, and with none of ours in flight sending
    /// pauses, the tick failing, until it is mined. A balance below `min_balance` pauses
    /// sending until a tick finds it funded, and an OP-stack operator fee until a tick
    /// finds it off.
    async fn step(&self) -> Result<(), Error> {
        let mut ticking = self.ticking.lock().await;
        let started = Instant::now();
        let head = gas::head(&self.provider, &self.config)
            .await
            .map_err(refused)?;
        let mined = self.provider.get_transaction_count(self.config.relayer);
        let mined = mined.block_id(head.at()).await?;
        let missing = self.watch_in_flight(&mut ticking, &head, mined).await?;
        self.charge_landed(&mut ticking, &head, mined).await?;
        let lag = self.config.receipt_lag_blocks;
        self.ledger.prune(&head, lag)?;

        let next = self.ledger.next_nonce()?;
        let idle = self.ledger.in_flight(mined)?.is_empty();
        let behind = idle && mined < next;
        let overdue = missing.values().any(|at| head.number >= at + lag);
        self.unexplained.store(behind || overdue, Relaxed);
        ticking.missing = missing;
        if mined > next && !self.paused.swap(true, Relaxed) {
            let ahead = format!("the key's nonce {mined} is past the ledger's {next}");
            tracing::error!("{ahead}: another sender's transaction; sending paused");
        }
        let balance = self.read_balance(&head).await?;
        if behind {
            return Err(format!(
                "the key's nonce {mined} is behind the ledger's {next} with none of our \
                 sends in flight: sending paused until it is mined"
            )
            .into());
        }
        if self.paused.load(Relaxed) || mined < next || !idle {
            return Ok(());
        }
        let floor = self.config.min_balance;
        if balance < floor {
            return Err(Stop::LowBalance(format!(
                "balance {balance} below min_balance {floor}: sending paused until it is \
                 funded"
            ))
            .into());
        }
        self.check_operator_fee(&head).await?;
        self.send_queue(&mut ticking, head, next, balance, started)
            .await
    }

    /// Watch each request in flight. Our nonces mined with no receipt of ours, and the
    /// block each was first seen at.
    async fn watch_in_flight(
        &self,
        ticking: &mut Ticking,
        head: &Head,
        mined: u64,
    ) -> Result<BTreeMap<u64, u64>, Error> {
        let in_flight = self.ledger.in_flight(mined)?;
        ticking
            .since
            .retain(|id, _| in_flight.iter().any(|r| r.id == *id));
        let mut missing = BTreeMap::new();
        for request in in_flight {
            let watched = self.watch(ticking, &request, head, mined).await;
            let read =
                self.strike_receipt(&mut ticking.receipt, request.id, watched, mined)?;
            if let Some(nonce) = read.flatten() {
                let first = ticking.missing.get(&nonce).unwrap_or(&head.number);
                missing.insert(nonce, *first);
            }
        }
        Ok(missing)
    }

    /// Read again the receipt of each landed request left uncharged, which is in flight
    /// again when a reorg removed it.
    async fn charge_landed(
        &self,
        ticking: &mut Ticking,
        head: &Head,
        mined: u64,
    ) -> Result<(), Error> {
        for (id, net) in self.ledger.uncharged()? {
            match self.resolve(&mut ticking.unread, id, net, head).await {
                Ok(false) => {
                    ticking.receipt.clear(id);
                    if self.ledger.back_in_flight(id)? {
                        ticking.since.insert(id, head.time);
                    }
                }
                resolved => {
                    self.strike_receipt(&mut ticking.receipt, id, resolved, mined)?;
                }
            }
        }
        Ok(())
    }

    /// The key's balance at `head`, kept for the metrics and [`Self::paused`].
    async fn read_balance(&self, head: &Head) -> Result<U256, Error> {
        let balance = self.provider.get_balance(self.config.relayer);
        let balance = balance.block_id(head.at()).await?;
        *self.balance.lock().unwrap_or_else(PoisonError::into_inner) = Some(balance);
        self.low.store(balance < self.config.min_balance, Relaxed);
        Ok(balance)
    }

    /// Fail the tick while the OP-stack operator fee is on. Read only with a request to
    /// send, or to see that it is off again.
    async fn check_operator_fee(&self, head: &Head) -> Result<(), Error> {
        if self.ledger.queued()?.is_none() && !self.operator_fee.load(Relaxed) {
            return Ok(());
        }
        let fee = gas::operator_fee(&self.provider, &self.config, head.at()).await;
        let fee = fee.map_err(refused)?;
        self.operator_fee
            .store(matches!(fee, OperatorFee::On(..)), Relaxed);
        let OperatorFee::On(s, c) = fee else {
            return Ok(());
        };
        Err(Stop::OperatorFee(format!(
            "the operator fee is on (scalar {s}, constant {c}), which no refund bounds: \
             sending paused until it is off"
        ))
        .into())
    }

    /// Send the oldest queued request; while one fails, the next at a head read again,
    /// until the tick has run [`FAILING_TICK`].
    async fn send_queue(
        &self,
        ticking: &mut Ticking,
        mut head: Head,
        nonce: u64,
        balance: U256,
        started: Instant,
    ) -> Result<(), Error> {
        while let Some(queued) = self.ledger.queued()? {
            let id = queued.id;
            let failed = self.send(ticking, queued, &head, nonce, balance).await?;
            ticking.send.clear(id); // out of the queue
            if !failed || started.elapsed() >= FAILING_TICK {
                break;
            }
            head = gas::head(&self.provider, &self.config)
                .await
                .map_err(refused)?;
        }
        Ok(())
    }

    /// Resolve `id` from a receipt of any of its transactions. With none, broadcast its
    /// send again until its window ends, never past its deadline, or it no longer runs,
    /// then cancel it. Its nonce when mined with no receipt of ours: another sender's,
    /// or a lagging node's.
    async fn watch(
        &self,
        ticking: &mut Ticking,
        request: &InFlight,
        head: &Head,
        mined: u64,
    ) -> Result<Option<u64>, Error> {
        let (id, refund) = (request.id, &request.refund);
        // A receipt that does not parse is returned, to be struck, after the watch.
        let unread = match self
            .resolve(&mut ticking.unread, id, refund.net, head)
            .await
        {
            Ok(true) => return Ok(None),
            Ok(false) => None,
            Err(e) if e.is::<Unreadable>() => Some(e),
            Err(e) => return Err(e),
        };
        let Some(sent) = self.ledger.sent(id)? else {
            return Ok(None);
        };
        if unread.is_none() && self.ledger.back_in_flight(id)? {
            ticking.since.insert(id, head.time); // a receipt a reorg removed
        }
        if mined > sent.nonce {
            return unread.map_or(Ok(Some(sent.nonce)), Err);
        }
        if self.resumed.contains(&sent.hashes[0]) {
            ticking.since.entry(id).or_insert(head.time);
        }
        let from = ticking.since.get(&id).copied().unwrap_or(sent.signed_at);
        let late = self.late(from).min(request.deadline);
        let last = sent.last()?;
        let over = last.cancel || head.time >= late;
        if over || !self.resend(&last, request, head, late).await? {
            self.cancel(id, &last, refund.l1_bound, head).await?;
        }
        unread.map_or(Ok(None), Err)
    }

    /// Record `id`'s receipt from any of its transactions with its charge, unless
    /// charged at its block already. Its balances unread, it waits `receipt_lag_blocks`
    /// from the first tick they failed to read. False with none.
    async fn resolve(
        &self,
        unread: &mut BTreeMap<B256, u64>,
        id: B256,
        net: U256,
        head: &Head,
    ) -> Result<bool, Error> {
        let Some(sent) = self.ledger.sent(id)? else {
            return Ok(false);
        };
        for (i, hash) in sent.hashes.iter().enumerate() {
            let Some((block, receipt)) = self.receipt(*hash).await? else {
                continue;
            };
            if self.ledger.charged_at(id, block)? {
                return Ok(true);
            }
            let cancel = i > 0;
            let first = unread.remove(&id).unwrap_or(head.number);
            let wait = head.number < first + self.config.receipt_lag_blocks;
            let charge = self.charge(cancel, &sent, &receipt, net, wait).await?;
            if charge.is_none() {
                unread.insert(id, first);
            }
            self.ledger.land(id, cancel, &receipt, charge)?;
            return Ok(true);
        }
        unread.remove(&id);
        Ok(false)
    }

    /// The receipt of `hash` and its block's hash, once it is in one. Read as any
    /// chain's, which keeps an OP-stack `l1Fee`.
    async fn receipt(
        &self,
        hash: B256,
    ) -> Result<Option<(B256, AnyTransactionReceipt)>, Error> {
        let get = self
            .provider
            .raw_request("eth_getTransactionReceipt".into(), (hash,));
        let receipt: Option<AnyTransactionReceipt> =
            get.await.map_err(|e| match e.is_deser_error() {
                true => unreadable(e),
                false => e.into(),
            })?;
        // A pending transaction's names no block.
        let mined = receipt.filter(|r| r.block_number.is_some());
        Ok(mined.and_then(|r| Some((r.block_hash?, r))))
    }

    /// What `receipt` of `sent`'s send, or of a cancel, cost the relayer: its gas and
    /// L1 fee, plus its value when a batch that ran skipped its refund; and R less the
    /// value it fronted refunded when the key's balance from the send's pinned block to
    /// the receipt's rose by at least that less `cost`, whoever's copy of the batch
    /// paid it. `None` with the balances unread while `wait`, else its gas and L1 fee,
    /// unattributed for a send and borne for a cancel. A cancel not refunded is the
    /// relayer's own; a send not refunded is unpaid.
    async fn charge(
        &self,
        cancel: bool,
        sent: &Sent,
        receipt: &AnyTransactionReceipt,
        net: U256,
        wait: bool,
    ) -> Result<Option<Charge>, Error> {
        let gas = U256::from(receipt.gas_used) * U256::from(receipt.effective_gas_price);
        let cost = gas + l1_fee(receipt).map_err(unreadable)?;
        let value = TxEnvelope::decode_2718(&mut &sent.send[..])
            .map_err(unreadable)?
            .value();
        let fronted = match receipt.status() && !cancel {
            true => value,
            false => U256::ZERO, // a revert returns it; a cancel sends none
        };
        // R less the value fronted: `R - value`, or R when a copy ran the batch.
        let received = net + value - fronted;
        Ok(match self.balances(sent.pinned, receipt).await {
            Ok((pinned, at)) if at + cost >= pinned + received => {
                Some(Charge::owed(cost, received, false))
            }
            Ok(_) if cancel => Some(Charge::borne(cost)),
            Ok(_) => Some(Charge::owed(cost + fronted, U256::ZERO, true)),
            Err(_) if wait => None,
            Err(e) => {
                let hash = receipt.transaction_hash;
                tracing::warn!("{hash} charged to the relayer: {e}");
                Some(match cancel {
                    true => Charge::borne(cost),
                    false => Charge::unattributed(cost),
                })
            }
        })
    }

    /// The key's balance at the canonical block `pinned` and after `receipt`'s block,
    /// read by block hash.
    async fn balances(
        &self,
        pinned: B256,
        receipt: &AnyTransactionReceipt,
    ) -> Result<(U256, U256), Error> {
        let hash = receipt.block_hash.ok_or("a receipt with no block hash")?;
        let balance = |at| self.provider.get_balance(self.config.relayer).block_id(at);
        let start = balance(BlockId::hash_canonical(pinned)).await?;
        Ok((start, balance(BlockId::hash(hash)).await?))
    }

    /// `result`, of reading `id`'s receipt: a success clears its strikes; a receipt that
    /// does not parse is struck, and charged at its worst after `node_error_ticks` once
    /// the mined count is past its nonce.
    fn strike_receipt<T>(
        &self,
        strikes: &mut Strikes,
        id: B256,
        result: Result<T, Error>,
        mined: u64,
    ) -> Result<Option<T>, Error> {
        let e = match result {
            Ok(t) => {
                strikes.clear(id);
                return Ok(Some(t));
            }
            Err(e) if e.is::<Unreadable>() => e,
            Err(e) => return Err(e),
        };
        let landed = self.ledger.nonce(id)?.is_some_and(|nonce| mined > nonce);
        if strikes.strike(id) < self.config.node_error_ticks || !landed {
            return Err(e);
        }
        tracing::warn!("{id} charged at its worst: its receipt: {e}");
        strikes.clear(id);
        self.ledger.charge_worst(id, &e).map(|()| None)
    }

    /// Sign the queued transaction at `nonce` with its fee cap at most the pinned
    /// block's fee bound and the tip read now, check its target and run it again at the
    /// pinned block, then commit and broadcast it. True when it failed instead, and the
    /// next may be sent: its cover no longer paying the floor at the L1 bound read now,
    /// its target or run failing for good, or the node refusing it for good; a node
    /// error on them or a refusal for now does so after `node_error_ticks` ticks in a
    /// row.
    async fn send(
        &self,
        ticking: &mut Ticking,
        queued: Queued,
        head: &Head,
        nonce: u64,
        balance: U256,
    ) -> Result<bool, Error> {
        let Queued { id, refund, .. } = queued;
        let tx: TransactionRequest = serde_json::from_str(&queued.tx)?;
        let (limit, value) = (tx.gas.unwrap_or_default(), tx.value.unwrap_or_default());
        let create = tx.to == Some(self.config.factory.into());
        // A node error here is not the request's, so it counts no strike.
        let l1 = gas::l1_fee_bound(&self.provider, &self.config, &tx, limit, head.at());
        let l1 = l1.await.map_err(refused)?;
        let cap = match self.fee_cap(&tx, &refund, l1, head) {
            Ok(cap) => cap,
            Err(refusal) => return self.fail(id, &refusal),
        };
        let tip = gas::tip(&self.provider, self.config.tip_percentile).await;
        let tx = tx
            .from(self.config.relayer)
            .nonce(nonce)
            .max_fee_per_gas(cap)
            .max_priority_fee_per_gas(tip.map_err(refused)?.min(cap));
        let attempt = self.sign(tx, false).await?;
        let worst = affordable(&attempt.raw, refund.for_send, l1)?;
        let required = worst + value;
        if balance < required {
            return self.fail(id, &Refusal::RelayerUnderfunded { balance, required });
        }
        let vouched = vouched(&self.provider, &self.config, queued.wallet, create).await;
        let late = self.late(head.time);
        let run = self.runs(&attempt.raw, queued.deadline, head, late).await;
        if let Err(refusal) = vouched.and(run) {
            return self.strike_send(&mut ticking.send, id, refusal);
        }
        self.ledger.commit(id, &attempt, worst, head)?;
        match self.first_broadcast(&attempt, &refund).await? {
            Some(refusal) => self.strike_send(&mut ticking.send, id, refusal),
            None => Ok(false),
        }
    }

    /// The fee cap `tx` is sent at: the least of its own, what its refund pays for at
    /// the L1 bound `l1` read now, and the pinned block's fee bound. `RefundTooLow` when
    /// that is under the floor.
    #[allow(clippy::result_large_err)] // the `Refusal` that a send fails for
    fn fee_cap(
        &self,
        tx: &TransactionRequest,
        refund: &Refund,
        l1: U256,
        head: &Head,
    ) -> Result<u128, Refusal> {
        let limit = U256::from(tx.gas.unwrap_or_default());
        let paid_for = refund.for_send.saturating_sub(l1) / limit;
        let paid_for = u128::try_from(paid_for).unwrap_or(u128::MAX);
        let cap = tx.max_fee_per_gas.unwrap_or_default().min(paid_for);
        let cap = cap.min(head.fee_bound(&self.config));
        if cap >= head.floor && refund.for_send >= l1 {
            return Ok(cap);
        }
        let gas = limit * U256::from(head.floor);
        let paid = refund.net + tx.value.unwrap_or_default();
        Err(Refusal::RefundTooLow {
            refund: paid,
            required: paid - refund.for_send + gas + l1.max(refund.l1_bound),
        })
    }

    /// Mark `id` failed for `refusal`; true, as the next may be sent.
    fn fail(&self, id: B256, refusal: &Refusal) -> Result<bool, Error> {
        self.ledger.fail(id, refusal)?;
        Ok(true)
    }

    /// `refusal` of `id`'s send: a node error that is not deterministic holds the queue
    /// as the tick's error for `node_error_ticks` ticks in a row; any other fails it.
    fn strike_send(
        &self,
        strikes: &mut Strikes,
        id: B256,
        refusal: Refusal,
    ) -> Result<bool, Error> {
        let n = self.config.node_error_ticks;
        match refusal {
            Refusal::Node(e) if !deterministic(&e) && strikes.strike(id) < n => {
                Err(e.into())
            }
            refusal => self.fail(id, &refusal),
        }
    }

    /// A 0-value self-send at `last`'s nonce, its worst at the L1 bound `l1`. The last
    /// cancel is sent again while the pinned base fee is at most its cap; past it, a new
    /// one is signed with its cap twice the base fee up to the max cancel fee, and its
    /// tip the market's; both at least 1.1× `last`'s.
    async fn cancel(
        &self,
        id: B256,
        last: &Attempt,
        l1: U256,
        head: &Head,
    ) -> Result<(), Error> {
        let tx = TxEnvelope::decode_2718(&mut &last.raw[..])?;
        if last.cancel && head.base_fee <= tx.max_fee_per_gas() {
            if !self.known(last).await? {
                self.broadcast(last).await;
            }
            return Ok(());
        }
        let more = |fee: u128| fee.saturating_mul(11).div_ceil(10);
        let percent = self.config.max_cancel_fee_percent.into();
        let max = head.base_fee.saturating_mul(percent) / 100;
        // Above `max` only after the base fee fell: within it at the send's base fee.
        let cap = head.base_fee.saturating_mul(2).min(max);
        let cap = cap.max(more(tx.max_fee_per_gas()));
        let tip = gas::tip(&self.provider, CANCEL_PERCENTILE)
            .await
            .map_err(refused)?;
        let tip = more(tx.max_priority_fee_per_gas().unwrap_or_default()).max(tip);
        let relayer = self.config.relayer;
        let cancel = TransactionRequest::default()
            .from(relayer)
            .to(relayer)
            .nonce(last.nonce)
            .gas_limit(21_000)
            .max_fee_per_gas(cap)
            .max_priority_fee_per_gas(tip.min(cap))
            .with_chain_id(self.config.chain_id);
        let attempt = self.sign(cancel, true).await?;
        let worst = most(&TxEnvelope::decode_2718(&mut &attempt.raw[..])?, l1);
        self.ledger.commit(id, &attempt, worst, head)?;
        if !self.known(&attempt).await? {
            self.broadcast(&attempt).await;
        }
        Ok(())
    }

    /// The end of the inclusion window of a send signed at `at`.
    fn late(&self, at: u64) -> u64 {
        at + self.config.inclusion_window.as_secs()
    }

    /// `tx` signed, a cancel when `cancel`.
    async fn sign(&self, tx: TransactionRequest, cancel: bool) -> Result<Attempt, Error> {
        let signed = self.provider.fill_and_sign_transaction(tx).await?;
        Attempt::read(signed.encoded_2718().into(), cancel)
    }

    /// `raw`, as it is sent but at any nonce, still runs at `head` and at `late`.
    async fn runs(
        &self,
        raw: &[u8],
        deadline: u64,
        head: &Head,
        late: u64,
    ) -> Result<(), Refusal> {
        let tx = TxEnvelope::decode_2718(&mut &raw[..]).map_err(node)?;
        let mut tx =
            TransactionRequest::from_transaction_with_sender(tx, self.config.relayer);
        tx.nonce = None;
        rerun(&self.provider, &tx, deadline, head.at(), late).await
    }

    /// Broadcast a first send. The node's refusal, when its pool names why
    /// ([`pool_refused`]): the send is uncommitted and its request queued again. On any
    /// other error the node may hold it, so it stays committed, to be watched. A
    /// refusal as a replacement pauses sending: a pending transaction of the key holds
    /// the nonce.
    async fn first_broadcast(
        &self,
        a: &Attempt,
        refund: &Refund,
    ) -> Result<Option<Refusal>, Error> {
        affordable(&a.raw, refund.for_send, refund.l1_bound)?;
        if self.known(a).await? {
            return Ok(None);
        }
        let Err(e) = self.provider.send_raw_transaction(&a.raw).await else {
            return Ok(None);
        };
        let message = e.as_error_resp().map(|r| r.message.to_string());
        let message = message.unwrap_or_default();
        if !pool_refused(&message) || self.known(a).await? {
            tracing::warn!("broadcast of {} refused, retried next tick: {e}", a.hash);
            return Ok(None);
        }
        self.ledger.uncommit(a)?;
        if words(&message).iter().any(|w| w == "replacement") {
            self.paused.store(true, Relaxed);
            let held = format!("the node refused send {}: {e}", a.hash);
            let held = format!("{held}; a pending transaction of the key holds it");
            return Err(format!("{held}: sending paused").into());
        }
        tracing::warn!("the node refused send {}: {e}", a.hash);
        Ok(Some(refusal(e)))
    }

    /// Broadcast the send `a` of `request` again. False when it no longer runs at `head`
    /// or at `late`, or the node refuses its run for good ([`deterministic`]).
    async fn resend(
        &self,
        a: &Attempt,
        request: &InFlight,
        head: &Head,
        late: u64,
    ) -> Result<bool, Error> {
        let refund = &request.refund;
        affordable(&a.raw, refund.for_send, refund.l1_bound)?;
        if self.known(a).await? {
            return Ok(true);
        }
        match self.runs(&a.raw, request.deadline, head, late).await {
            Err(Refusal::Node(e)) if !deterministic(&e) => return Err(e.into()),
            Err(_) => return Ok(false),
            Ok(()) => {}
        }
        self.broadcast(a).await;
        Ok(true)
    }

    /// Broadcast `a`; when the node refuses it, the next tick tries again.
    async fn broadcast(&self, a: &Attempt) {
        if let Err(e) = self.provider.send_raw_transaction(&a.raw).await {
            tracing::warn!("broadcast of {} refused, retried next tick: {e}", a.hash);
        }
    }

    /// The node has `a`.
    async fn known(&self, a: &Attempt) -> Result<bool, Error> {
        let found = self.provider.get_transaction_by_hash(a.hash).await?;
        Ok(found.is_some())
    }
}

/// A request's id: its chain, target, calldata and value.
fn request_id(chain_id: u64, call: &TransactionRequest, value: U256) -> B256 {
    let to = TransactionBuilder::to(call).unwrap_or_default();
    let input = TransactionBuilder::input(call).cloned().unwrap_or_default();
    keccak256((U256::from(chain_id), to, input, value).abi_encode_params())
}

/// `mined` lies between the lowest nonce in flight and the next nonce, and each nonce
/// in flight below it has a receipt for one of its transactions.
async fn explained<P: Provider>(
    provider: &P,
    ledger: &Ledger,
    mined: u64,
    next: u64,
) -> Result<(), Error> {
    let in_flight = ledger.hashes_in_flight(mined)?;
    let lowest = in_flight.iter().map(|(nonce, _)| *nonce).min();
    let mut explained = (lowest.unwrap_or(next)..=next).contains(&mined);
    for (_, hashes) in in_flight.iter().filter(|(nonce, _)| *nonce < mined) {
        let mut landed = false;
        for hash in hashes {
            landed |= provider.get_transaction_receipt(*hash).await?.is_some();
        }
        explained &= landed;
    }
    if !explained {
        let drift = format!("nonce drift: mined {mined}, stored next {next}");
        let fix = "start again once the node serves our receipts; if it persists, \
                   inspect the key's nonce, then start on a fresh database file";
        return Err(format!("{drift}: {fix}").into());
    }
    Ok(())
}

/// The send `raw` costs at most `R - value`: its gas at its cap plus the L1 bound.
/// Returns its [`most`].
fn affordable(raw: &[u8], net: U256, l1: U256) -> Result<U256, Error> {
    let worst = most(&TxEnvelope::decode_2718(&mut &raw[..])?, l1);
    if worst > net {
        return Err(format!("a send costs up to {worst}, above R - value {net}").into());
    }
    Ok(worst)
}

/// The most `tx` costs at the L1 bound `l1`: its gas at its cap and `l1`.
fn most(tx: &TxEnvelope, l1: U256) -> U256 {
    U256::from(tx.gas_limit()) * U256::from(tx.max_fee_per_gas()) + l1
}

/// A receipt's `l1Fee`; 0 on a chain without one.
fn l1_fee(receipt: &AnyTransactionReceipt) -> Result<U256, Error> {
    let l1 = receipt.other.get_deserialized::<U256>("l1Fee");
    Ok(l1.transpose()?.unwrap_or_default())
}

fn refused(refusal: Refusal) -> Error {
    format!("{refusal:?}").into()
}

/// A receipt or attempt that does not parse, struck as a node error on a run is.
#[derive(Debug)]
struct Unreadable(String);

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

fn unreadable(e: impl fmt::Display) -> Error {
    Box::new(Unreadable(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_costing_exactly_its_cover_is_affordable() {
        let mut tx = alloy::consensus::TxEip1559::default();
        (tx.gas_limit, tx.max_fee_per_gas, tx.value) = (100, 7, U256::from(5));
        let signature = alloy::primitives::Signature::test_signature();
        let raw = TxEnvelope::new_unhashed(tx.into(), signature).encoded_2718();
        let (net, l1) = (U256::from(703), U256::from(3));
        assert_eq!(affordable(&raw, net, l1).unwrap(), U256::from(703));
        assert!(affordable(&raw, net - U256::ONE, l1).is_err());
    }
}
