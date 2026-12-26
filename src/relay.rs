//! The sender. A tick looks for the receipts of what is in flight, sends again or cancels
//! what has none, and then sends the oldest queued request.
//!
//! - One request is in flight at a time, and nothing else uses the key's nonces.
//! - A transaction is committed to the ledger before it is broadcast, so a tick that is
//!   dropped, or a crash, loses none.
//! - A tick reads the chain at one block, so the nonce, the balance and a send's checks
//!   agree. After a request fails, the next one is checked at a new block.
//!
//! What a send cost beyond its refund is charged to its identity, which repays it before
//! another batch of it is taken.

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
    sol_types::{
        SolError,
        SolValue,
    },
};
use libid_contracts::bindings::wallet::IWebWallet;
use libid_limits::ClientKey;
use tokio::time::Instant;

use crate::{
    check::{
        decode,
        execute_root,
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
        Root,
        Status,
    },
    Error,
};

/// An [`Error`] that callers tell apart.
#[derive(Debug)]
pub enum Stop {
    /// No request has this id.
    Unknown,
    /// The balance is below `min_balance`, so sending is paused.
    LowBalance(String),
    /// The OP-stack operator fee is on, so sending is paused.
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

/// [`Relayer::failing_tick`] at start.
const FAILING_TICK: Duration = Duration::from_secs(5);

/// What a tick leaves for the next one. Its lock lets one tick run at a time.
#[derive(Default)]
struct Ticking {
    /// Node errors on the queued request being sent.
    send: Strikes,
    /// Receipts that did not parse.
    receipt: Strikes,
    /// Our nonces that are mined with no receipt of ours, and the block each was first
    /// seen so at.
    missing: BTreeMap<u64, u64>,
    /// When the window of a send starts, if that is not when it was signed. A send that
    /// was in flight at start, or that a reorg brought back, gets a new window at the
    /// block time it is first watched at.
    since: BTreeMap<B256, u64>,
    /// The block at which each receipt's balances first failed to read.
    unread: BTreeMap<B256, u64>,
}

/// How many ticks in a row each request had an error.
#[derive(Default)]
struct Strikes(BTreeMap<B256, u32>);

impl Strikes {
    /// Count an error on `id`. Returns its ticks in a row.
    fn strike(&mut self, id: B256) -> u32 {
        let n = self.0.entry(id).or_default();
        *n += 1;
        *n
    }

    fn clear(&mut self, id: B256) {
        self.0.remove(&id);
    }
}

/// The relayer of one chain and one key. While it holds the lock on its database, it is
/// the only writer of the key's nonces.
pub struct Relayer<P> {
    pub(crate) provider: P,
    config: Config,
    ledger: Ledger,
    /// The hashes of the sends that were in flight at start.
    resumed: BTreeSet<B256>,
    /// Another sender used the key, or a pending transaction of the key holds our nonce.
    /// Only a restart clears it.
    paused: AtomicBool,
    /// The balance is below `min_balance`.
    low: AtomicBool,
    /// A nonce of ours was mined and no receipt of ours showed up for
    /// `receipt_lag_blocks`, or a nonce of ours is not mined and nothing of ours is in
    /// flight.
    unexplained: AtomicBool,
    /// The OP-stack operator fee was on when last read.
    operator_fee: AtomicBool,
    /// The balance at the last tick.
    balance: Mutex<Option<U256>>,
    ticking: tokio::sync::Mutex<Ticking>,
    /// How long a tick keeps trying queued requests while they fail. The rest wait for
    /// the next tick.
    pub failing_tick: Duration,
}

impl<P: Provider> Relayer<P> {
    /// Lock and open `db`, and check that the stored sends explain the key's nonce. A new
    /// database starts at that nonce. `provider` signs with the relayer's key.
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
            failing_tick: FAILING_TICK,
        })
    }

    /// [`Self::submit`] with no client known. Returns the id.
    pub async fn relay(&self, request: &Request) -> Result<B256, Refusal> {
        self.submit(request, None).await.map(|(id, _)| id)
    }

    /// Quote `draft`, with what the relayer asks of its identity.
    pub async fn quote(&self, draft: &Draft) -> Result<Quote, Refusal> {
        let terms = |identity| self.ledger.terms(identity);
        draft.quote_with(&self.provider, &self.config, terms).await
    }

    /// Check `request` and queue it. Returns its id and status. `client` is the IP it
    /// came from, when known.
    ///
    /// A request that is stored already is not checked again. One that failed is, and is
    /// queued again under the same id.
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

    /// The status of `id` and its transactions, or [`Stop::Unknown`].
    pub async fn status(&self, id: B256) -> Result<Report, Error> {
        Ok(self.ledger.report(id)?.ok_or(Stop::Unknown)?)
    }

    /// Whether sending is paused: another sender uses the key, a nonce of ours is mined
    /// with no receipt or is not mined with nothing in flight, the balance is low, or the
    /// OP-stack operator fee is on.
    pub fn paused(&self) -> bool {
        let (low, unexplained) = (self.low.load(Relaxed), self.unexplained.load(Relaxed));
        let fee = self.operator_fee.load(Relaxed);
        self.paused.load(Relaxed) || low || unexplained || fee
    }

    /// The configuration it runs with.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The key's balance at the last tick.
    pub(crate) fn balance(&self) -> Option<U256> {
        *self.balance.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What all identities owe.
    pub fn debt(&self) -> Result<U256, Error> {
        self.ledger.debt()
    }

    /// How many seconds the oldest queued or sent request has been in that state.
    pub fn oldest_in_flight(&self) -> Result<Option<u64>, Error> {
        self.ledger.oldest_in_flight()
    }

    /// Run [`Self::step`], for at most `tick_timeout`. It can be dropped at any point: a
    /// send is committed before it is broadcast, so the next tick finds it.
    pub async fn tick(&self) -> Result<(), Error> {
        let limit = self.config.tick_timeout;
        let step = tokio::time::timeout(limit, self.step()).await;
        step.map_err(|_| format!("a tick ran over tick_timeout {limit:?}: dropped"))?
    }

    /// One tick, at the latest block:
    /// 1. Follow up what is in flight, and charge what landed.
    /// 2. Drop the rows that are done.
    /// 3. Compare the key's nonce with the ledger's, and read its balance. Either may
    ///    pause sending.
    /// 4. When nothing is in flight and sending is not paused, send the oldest queued
    ///    request.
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

    /// Watch each request in flight. Returns our nonces that are mined with no receipt of
    /// ours, and the block each was first seen so at.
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

    /// Read the receipt again of each request that landed and is not charged yet. When a
    /// reorg removed the receipt, the request is in flight again.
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

    /// Read the key's balance, and keep it for [`Self::balance`] and [`Self::paused`].
    async fn read_balance(&self, head: &Head) -> Result<U256, Error> {
        let balance = self.provider.get_balance(self.config.relayer);
        let balance = balance.block_id(head.at()).await?;
        *self.balance.lock().unwrap_or_else(PoisonError::into_inner) = Some(balance);
        self.low.store(balance < self.config.min_balance, Relaxed);
        Ok(balance)
    }

    /// Fail the tick while the OP-stack operator fee is on, as no refund bounds it. It is
    /// read only when there is a request to send, or to see that it went off.
    async fn check_operator_fee(&self, head: &Head) -> Result<(), Error> {
        if self.ledger.queued(head.time)?.is_none() && !self.operator_fee.load(Relaxed) {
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

    /// Send the oldest queued request. When it fails, try the next one at a new head,
    /// until the tick has run for `failing_tick`.
    async fn send_queue(
        &self,
        ticking: &mut Ticking,
        mut head: Head,
        nonce: u64,
        balance: U256,
        started: Instant,
    ) -> Result<(), Error> {
        while let Some(queued) = self.ledger.queued(head.time)? {
            let id = queued.id;
            let failed = self.send(ticking, queued, &head, nonce, balance).await?;
            ticking.send.clear(id); // out of the queue
            if !failed || started.elapsed() >= self.failing_tick {
                break;
            }
            head = gas::head(&self.provider, &self.config)
                .await
                .map_err(refused)?;
        }
        Ok(())
    }

    /// Look for a receipt of `request`. Without one, send it again until its window or
    /// its deadline ends or it no longer runs, then cancel it.
    ///
    /// Returns its nonce when that is mined and there is no receipt: another sender used
    /// it, or the node lags behind.
    async fn watch(
        &self,
        ticking: &mut Ticking,
        request: &InFlight,
        head: &Head,
        mined: u64,
    ) -> Result<Option<u64>, Error> {
        let (id, refund) = (request.id, &request.refund);
        // An unreadable receipt does not stop the watch: its error is returned at the end.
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
        let why = if last.cancel || head.time >= late {
            Some(format!(
                "not mined by {late}, the chain is at {}",
                head.time
            ))
        } else {
            let refusal = self.resend(&last, request, head, late).await?;
            refusal.map(|refusal| format!("it no longer runs: {refusal:?}"))
        };
        if let Some(why) = why {
            self.cancel(id, &last, &why, refund.l1_bound, head).await?;
        }
        unread.map_or(Ok(None), Err)
    }

    /// Look for a receipt of any of `id`'s transactions, and record it with its charge.
    /// When the balances that the charge needs do not read, the charge waits for up to
    /// `receipt_lag_blocks`. False without a receipt.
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
            match charge {
                None => {
                    unread.insert(id, first);
                }
                Some(c) if !sent.reserved.is_zero() && !c.refunded.is_zero() => {
                    self.queue_second(id, &sent, block, &receipt).await?;
                }
                Some(_) => {}
            }
            self.ledger.land(id, cancel, &receipt, charge)?;
            return Ok(true);
        }
        unread.remove(&id);
        Ok(false)
    }

    /// Queue the second step of `id`: `executeRoot` of the operation its batch queued, as
    /// `receipt` logs it. None when the wallet's delay grew over `max_root_delay` since
    /// the request was checked. It is queued before the batch is recorded as landed, so a
    /// crash between the two queues it again.
    async fn queue_second(
        &self,
        id: B256,
        sent: &Sent,
        block: B256,
        receipt: &AnyTransactionReceipt,
    ) -> Result<(), Error> {
        let logs = receipt.logs().iter().filter(|l| l.address() == sent.wallet);
        let mut queued =
            logs.filter_map(|l| l.log_decode::<IWebWallet::RootQueued>().ok());
        let Some(queued) = queued.next() else {
            return Ok(());
        };
        let (c, ready_at) = (&self.config, queued.inner.readyAt.to::<u64>());
        let landed = self.provider.get_block_by_hash(block).await?;
        let landed = landed.ok_or("no block of a receipt")?.header.timestamp;
        if ready_at > landed + c.max_root_delay.as_secs().max(1) {
            return Ok(());
        }
        let tx = execute_root(sent.wallet, queued.inner.id).with_chain_id(c.chain_id);
        self.ledger
            .queue_second(id, &tx.max_fee_per_gas(u128::MAX), ready_at)
    }

    /// The receipt of `hash` and its block's hash, once it is in a block. It is read as
    /// any chain's receipt, which keeps an OP-stack `l1Fee`.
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
        // A pending transaction's receipt names no block.
        let mined = receipt.filter(|r| r.block_number.is_some());
        Ok(mined.and_then(|r| Some((r.block_hash?, r))))
    }

    /// What `receipt` cost the relayer, and what came back.
    ///
    /// The key's balance shows whether the refund landed, whoever sent the batch: it rose
    /// from the block the send was checked at by at least the refund less the cost.
    /// Without a refund the identity owes what a send cost, and the relayer bears what a
    /// cancel cost.
    ///
    /// A second step brings no refund: the relayer bears it, from what the batch's refund
    /// kept for it. After a reorg it may land in the batch's own block, so the batch's
    /// balance may be that much lower.
    ///
    /// When the balances do not read, `None` while `wait`; after that the relayer bears
    /// the cost.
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
        if sent.is_second {
            return Ok(Some(Charge::borne(cost)));
        }
        let value = TxEnvelope::decode_2718(&mut &sent.send[..])
            .map_err(unreadable)?
            .value();
        let fronted = match receipt.status() && !cancel {
            true => value,
            false => U256::ZERO, // a revert returns it; a cancel sends none
        };
        // All of R when the value was another sender's, whose copy of the batch landed.
        let received = net + value - fronted;
        Ok(match self.balances(sent.pinned, receipt).await {
            Ok((pinned, at)) if at + cost + sent.reserved >= pinned + received => {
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

    /// The key's balance at the block `pinned`, which must still be canonical, and after
    /// `receipt`'s block.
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

    /// Pass on `result`, of reading `id`'s receipt, with an error for a receipt that does
    /// not parse. After `node_error_ticks` such ticks, and once its nonce is mined, `id`
    /// is charged the most it can have cost instead.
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

    /// Sign and broadcast a queued request. True when it failed, so that the next one may
    /// be sent.
    ///
    /// Its price, target and run are checked again at this block, before it is committed.
    /// A node error on the last two, or a refusal that may pass, holds the queue for
    /// `node_error_ticks` ticks before the request fails. A second step waits instead.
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
        // A node error here is not about this request, so it is no strike.
        let l1 = gas::l1_fee_bound(&self.provider, &self.config, &tx, limit, head.at());
        let l1 = l1.await.map_err(refused)?;
        let cap = match self.fee_cap(&tx, &refund, l1, head) {
            Ok(cap) => cap,
            Err(refusal) => return self.refuse(&mut ticking.send, id, refusal, head),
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
            let refusal = Refusal::RelayerUnderfunded { balance, required };
            return self.refuse(&mut ticking.send, id, refusal, head);
        }
        let vouched = vouched(&self.provider, &self.config, queued.wallet, create).await;
        let late = self.late(head.time);
        let run = self.runs(&attempt.raw, queued.deadline, head, late).await;
        if let Err(refusal) = vouched.and(run) {
            return self.refuse(&mut ticking.send, id, refusal, head);
        }
        if !self.ledger.commit(id, &attempt, worst, head)? {
            return Ok(true);
        }
        match self.first_broadcast(&attempt, &refund).await? {
            Some(refusal) => self.refuse(&mut ticking.send, id, refusal, head),
            None => Ok(false),
        }
    }

    /// The fee cap to send `tx` at: its own, unless the refund pays for less at the
    /// current L1 fee bound `l1`, or the block's fee bound is lower. `RefundTooLow` when
    /// that is under the floor, the least a send may cap at.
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

    /// Fail `id` for `refusal`, or put off a second step whose refusal may pass, while its
    /// time lasts. A node error that may pass is the tick's error instead, which holds the
    /// queue, until it has lasted `node_error_ticks` ticks in a row. Else true, for
    /// [`Self::send`] to return.
    fn refuse(
        &self,
        strikes: &mut Strikes,
        id: B256,
        refusal: Refusal,
        head: &Head,
    ) -> Result<bool, Error> {
        let n = self.config.node_error_ticks;
        match refusal {
            r if may_pass(&r) && self.ledger.put_off(id, head.time)? => {}
            Refusal::Node(e) if !deterministic(&e) && strikes.strike(id) < n => {
                return Err(e.into())
            }
            refusal => self.ledger.fail(id, &refusal)?,
        }
        Ok(true)
    }

    /// Replace `last` with a transfer of 0 to the relayer itself, at the same nonce. `l1`
    /// is the L1 fee bound for the most it can cost. A send's cancel is logged with `why`
    /// once it is stored.
    ///
    /// The last cancel is broadcast again while its cap covers the base fee. After that a
    /// new one is signed. Its cap is twice the base fee, within the max cancel fee, and
    /// its tip the market's, but both are at least 1.1× the last ones, or the node would
    /// not replace it.
    async fn cancel(
        &self,
        id: B256,
        last: &Attempt,
        why: &str,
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
        // Over `max` only when the base fee fell since the send.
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
        if !last.cancel {
            tracing::warn!("cancelling {id}, sent as {}: {why}", last.hash);
        }
        if !self.known(&attempt).await? {
            self.broadcast(&attempt).await;
        }
        Ok(())
    }

    /// The end of an inclusion window that starts at `at`.
    fn late(&self, at: u64) -> u64 {
        at + self.config.inclusion_window.as_secs()
    }

    /// Sign `tx`, a cancel or a send.
    async fn sign(&self, tx: TransactionRequest, cancel: bool) -> Result<Attempt, Error> {
        let signed = self.provider.fill_and_sign_transaction(tx).await?;
        Attempt::read(signed.encoded_2718().into(), cancel)
    }

    /// Check that the signed `raw` still runs, at `head` and at `late`, whatever the
    /// nonce.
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

    /// Broadcast a send for the first time.
    ///
    /// When the node's pool refuses it and says why, it is uncommitted, its request is
    /// queued again, and the refusal is returned. After any other error the node may hold
    /// it, so it stays committed and is watched. A refusal as a replacement means that a
    /// pending transaction of the key holds the nonce, which pauses sending.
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

    /// Broadcast the send of `request` again, unless the node has it. The refusal when it
    /// no longer runs, or the node refuses its run for good.
    async fn resend(
        &self,
        a: &Attempt,
        request: &InFlight,
        head: &Head,
        late: u64,
    ) -> Result<Option<Refusal>, Error> {
        let refund = &request.refund;
        affordable(&a.raw, refund.for_send, refund.l1_bound)?;
        if self.known(a).await? {
            return Ok(None);
        }
        match self.runs(&a.raw, request.deadline, head, late).await {
            Err(Refusal::Node(e)) if !deterministic(&e) => return Err(e.into()),
            Err(refusal) => return Ok(Some(refusal)),
            Ok(()) => {}
        }
        self.broadcast(a).await;
        Ok(None)
    }

    /// Broadcast `a`. A refusal is only logged, as the next tick tries again.
    async fn broadcast(&self, a: &Attempt) {
        if let Err(e) = self.provider.send_raw_transaction(&a.raw).await {
            tracing::warn!("broadcast of {} refused, retried next tick: {e}", a.hash);
        }
    }

    /// Whether the node has `a`.
    async fn known(&self, a: &Attempt) -> Result<bool, Error> {
        let found = self.provider.get_transaction_by_hash(a.hash).await?;
        Ok(found.is_some())
    }
}

/// A request's id, the hash of its chain, target, calldata and value.
fn request_id(chain_id: u64, call: &TransactionRequest, value: U256) -> B256 {
    let to = TransactionBuilder::to(call).unwrap_or_default();
    let input = TransactionBuilder::input(call).cloned().unwrap_or_default();
    keccak256((U256::from(chain_id), to, input, value).abi_encode_params())
}

/// Check that the sends in flight explain the key's nonce. `mined` must lie between the
/// lowest nonce in flight and the next nonce, and each nonce in flight below it must have
/// a receipt.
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

/// Whether a second step refused for `refusal` may run later.
fn may_pass(refusal: &Refusal) -> bool {
    let not_ready = IWebWallet::RootOperationNotReady::SELECTOR;
    match refusal {
        Refusal::RefundTooLow { .. } | Refusal::RelayerUnderfunded { .. } => true,
        Refusal::Reverted { data, .. } => data.starts_with(&not_ready),
        Refusal::Node(e) => !deterministic(e),
        _ => false,
    }
}

/// The most the send `raw` can cost at the L1 fee bound `l1`. An error when that is over
/// `net`, what its refund pays for.
fn affordable(raw: &[u8], net: U256, l1: U256) -> Result<U256, Error> {
    let worst = most(&TxEnvelope::decode_2718(&mut &raw[..])?, l1);
    if worst > net {
        return Err(format!("a send costs up to {worst}, above R - value {net}").into());
    }
    Ok(worst)
}

/// The most `tx` can cost: its gas at its fee cap, and the L1 fee bound `l1`.
fn most(tx: &TxEnvelope, l1: U256) -> U256 {
    U256::from(tx.gas_limit()) * U256::from(tx.max_fee_per_gas()) + l1
}

/// A receipt's `l1Fee`; 0 on a chain that has none.
fn l1_fee(receipt: &AnyTransactionReceipt) -> Result<U256, Error> {
    let l1 = receipt.other.get_deserialized::<U256>("l1Fee");
    Ok(l1.transpose()?.unwrap_or_default())
}

fn refused(refusal: Refusal) -> Error {
    format!("{refusal:?}").into()
}

/// A receipt that does not parse, or the stored send that its charge needs. It counts as
/// a strike.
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
    #[test]
    fn a_second_step_waits_only_for_what_may_pass() {
        let wallet = |data: Vec<u8>| crate::check::reverted(data.into());
        let id = B256::ZERO;
        let zero = U256::ZERO;
        let node = |e: &str| Refusal::Node(format!("the node answered: {e} (-32000)"));
        let waits = [
            wallet(IWebWallet::RootOperationNotReady { id }.abi_encode()),
            Refusal::RefundTooLow {
                refund: zero,
                required: zero,
            },
            Refusal::RelayerUnderfunded {
                balance: zero,
                required: zero,
            },
            Refusal::Node("connection reset".into()),
            node("txpool is full"),
        ];
        let fails = [
            wallet(IWebWallet::RootOperationUnknown { id }.abi_encode()),
            wallet(IWebWallet::RootOperationVoid { id }.abi_encode()),
            wallet(vec![]),
            node("OversizedData"),
            Refusal::UnknownWallet,
        ];
        assert!(waits.iter().all(may_pass), "{waits:?}");
        assert!(!fails.iter().any(may_pass), "{fails:?}");
    }
}
