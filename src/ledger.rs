//! The relayer's database. One row per genesis identity holds its last request: the
//! transaction to send, what was signed for it, and what that cost. A second row holds
//! the request's second step, when it has one. Beside the rows are the key's next nonce,
//! what each identity owes, and the gas its windows count.
//!
//! A receipt can move to another block or vanish in a reorg. So a row's [`Charge`] is
//! never added to: booking one takes back the one before it.

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
    },
    fs::{
        File,
        TryLockError,
    },
    path::{
        Path,
        PathBuf,
    },
    sync::{
        Mutex,
        MutexGuard,
        PoisonError,
    },
    time::Duration,
};

use alloy::{
    consensus::{
        Transaction,
        TxEnvelope,
    },
    eips::Decodable2718,
    network::{
        AnyTransactionReceipt,
        ReceiptResponse,
    },
    primitives::{
        keccak256,
        Address,
        Bytes,
        B256,
        U256,
    },
    rpc::types::TransactionRequest,
};
use libid_limits::{
    ClientKey,
    WindowLimits,
};
use rusqlite::{
    params,
    Connection,
    OptionalExtension,
    Params,
    Row,
};

use crate::{
    check::{
        ledger_failure,
        reverted,
        Checked,
        Identity,
        Refusal,
        Terms,
    },
    config::Config,
    gas::Head,
    logs,
    Error,
};

/// How long a failed request can still be read, unless its identity's next request takes
/// the row.
const FAILED_KEPT: Duration = Duration::from_secs(3600);

/// How long after it is ready a second step that is refused may wait to be sent.
const STEP_WAIT: Duration = Duration::from_secs(600);

/// How long a second step that was refused waits for its next try.
const STEP_PAUSE: Duration = Duration::from_secs(15);

/// The `dimension` of an identity's gas windows.
const NODE_GAS: &str = "node-gas";

/// The `dimension` of a client IP's gas windows.
const IP_GAS: &str = "ip-gas";

/// The schema version a database must have, in `PRAGMA user_version`.
const VERSION: i32 = 15;

/// The tables, created in a new database.
const SCHEMA: &str = include_str!("schema.sql");

/// A row that landed and is not charged yet.
const UNCHARGED: &str = "status IN ('included', 'cancelled') AND loss IS NULL";

/// A row in flight when `?1` transactions of the key are mined: it is sent, or it landed
/// at a nonce that a reorg took back.
const IN_FLIGHT: &str =
    "status = 'sent' OR (status IN ('included', 'cancelled') AND nonce >= ?1)";

/// What a request's refund pays for. R is what the batch pays the relayer, and `value` is
/// what the relayer sends along with it.
#[derive(Clone, Copy)]
pub(crate) struct Refund {
    /// `R - value`.
    pub(crate) net: U256,
    /// What is left of `net` for the send, after the debt it repays, the surcharge and
    /// what it keeps for the second step.
    pub(crate) for_send: U256,
    /// The L1 fee bound the request was checked with.
    pub(crate) l1_bound: U256,
}

pub(crate) struct Queued {
    pub(crate) id: B256,
    /// The transaction to send, as JSON.
    pub(crate) tx: String,
    pub(crate) wallet: Address,
    pub(crate) deadline: u64,
    pub(crate) refund: Refund,
}

pub(crate) struct InFlight {
    pub(crate) id: B256,
    pub(crate) deadline: u64,
    pub(crate) refund: Refund,
}

/// What a landed transaction cost the relayer, and what came back.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Charge {
    /// Its gas and L1 fee. Also the value it sent along, when the batch ran without its
    /// refund.
    pub(crate) spent: U256,
    /// R less the value it sent along; 0 without a refund.
    pub(crate) refunded: U256,
    /// What its identity owes for it; 0 when the relayer bears it.
    pub(crate) loss: U256,
    /// The send landed, reverted or not, and no refund came.
    pub(crate) unpaid: bool,
    /// The relayer cannot tell what landed. The debt that the request was to repay then
    /// counts as repaid.
    pub(crate) unattributed: bool,
}

impl Charge {
    /// Its identity owes what the refund did not cover.
    pub(crate) fn owed(spent: U256, refunded: U256, unpaid: bool) -> Self {
        let loss = spent.saturating_sub(refunded);
        Self {
            spent,
            refunded,
            loss,
            unpaid,
            unattributed: false,
        }
    }

    /// The relayer bears it.
    pub(crate) fn borne(spent: U256) -> Self {
        Self {
            spent,
            ..Self::default()
        }
    }

    /// The relayer bears it, as it cannot tell what landed.
    pub(crate) fn unattributed(spent: U256) -> Self {
        Self {
            unattributed: true,
            ..Self::borne(spent)
        }
    }

    /// What it changes in the books. `owed` is the debt that its request was to repay,
    /// and `repay` is whether there was any.
    fn effect(&self, owed: U256, repay: bool) -> Effect {
        let refunded = !self.refunded.is_zero();
        Effect {
            spent: self.spent,
            repaid: self.refunded,
            raised: self.loss,
            cleared: if refunded || self.unattributed {
                owed
            } else {
                U256::ZERO
            },
            repays: refunded.into(),
            failed_repays: (repay && self.unpaid).into(),
        }
    }
}

/// What a charge changes in the ledger's totals and for its identity.
#[derive(Debug, Default)]
struct Effect {
    /// Added to the total spent.
    spent: U256,
    /// Added to the total repaid.
    repaid: U256,
    /// Added to the identity's debt.
    raised: U256,
    /// Taken off the identity's debt.
    cleared: U256,
    /// Added to the identity's count of refunded requests.
    repays: i64,
    /// Added to the identity's count of repays that brought no refund.
    failed_repays: i64,
}

/// A row's status.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Queued,
    Sent,
    Included,
    Cancelled,
    Failed,
}

impl State {
    /// The status as stored, which the API answers too.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sent => "sent",
            Self::Included => "included",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// Where a request stands.
#[derive(Debug)]
pub enum Status {
    /// Accepted, not yet sent.
    Queued,
    /// Sent, with no receipt yet.
    Sent,
    /// Mined in `block`.
    Included {
        /// The block of its receipt.
        block: u64,
        /// The batch reverted.
        reverted: bool,
    },
    /// Replaced by a cancel that landed. It is not queued again.
    Cancelled,
    /// Refused before or at its first broadcast. Or its receipt did not parse, as `Node`.
    Failed(Refusal),
}

/// A request's status and the transactions signed for it.
#[derive(Debug)]
pub struct Report {
    /// Where the request stands.
    pub status: Status,
    /// Its send, then its cancels.
    pub tx_hashes: Vec<B256>,
    /// Its second step, when its refund pays for one.
    pub root: Option<Root>,
}

/// Where a request's second step stands: `executeRoot` of the operation its batch queued.
#[derive(Debug)]
pub enum Root {
    /// The batch has not landed, or is not charged yet.
    Waiting,
    /// The batch landed or failed without a second step to send.
    Skipped,
    /// Queued, or further.
    Step(Box<Report>),
}

/// A signed transaction. It is committed at its nonce before it is broadcast.
pub(crate) struct Attempt {
    pub(crate) hash: B256,
    pub(crate) nonce: u64,
    pub(crate) cancel: bool,
    pub(crate) raw: Bytes,
}

impl Attempt {
    /// Decode the stored `raw`.
    pub(crate) fn read(raw: Bytes, cancel: bool) -> Result<Self, Error> {
        let tx = TxEnvelope::decode_2718(&mut &raw[..])?;
        Ok(Self {
            hash: *tx.tx_hash(),
            nonce: tx.nonce(),
            cancel,
            raw,
        })
    }
}

/// The id of the second step of the request `id`.
fn second(id: B256) -> B256 {
    keccak256(id)
}

/// What was signed for a row.
pub(crate) struct Sent {
    pub(crate) wallet: Address,
    /// What its refund keeps for a second step, 0 without one.
    pub(crate) reserved: U256,
    /// It is a second step, which its batch's refund paid for.
    pub(crate) is_second: bool,
    pub(crate) nonce: u64,
    /// The send's hash, then each cancel's.
    pub(crate) hashes: Vec<B256>,
    pub(crate) send: Bytes,
    /// The last cancel.
    pub(crate) cancel: Option<Bytes>,
    /// The time of the block the send was checked at.
    pub(crate) signed_at: u64,
    /// That block's hash.
    pub(crate) pinned: B256,
}

impl Sent {
    /// The transaction signed last.
    pub(crate) fn last(&self) -> Result<Attempt, Error> {
        match &self.cancel {
            Some(cancel) => Attempt::read(cancel.clone(), true),
            None => Attempt::read(self.send.clone(), false),
        }
    }
}

/// The database, locked against other relayers while it is open.
pub(crate) struct Ledger {
    db: Mutex<Connection>,
    /// The limits on the gas of an identity's session batches.
    per_node: WindowLimits,
    /// The limits on the gas of a client IP's batches.
    per_ip: Option<WindowLimits>,
    /// How long a batch that brought no refund holds its client IP.
    loss_hold: Duration,
    _lock: File,
}

impl Ledger {
    /// Lock and open the database at `db`. A new one gets its tables.
    pub(crate) fn open(db: &Path, config: &Config) -> Result<Self, Error> {
        let mut lock = db.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        let unopened =
            |path: &Path, e: String| format!("{} cannot be opened: {e}", path.display());
        let file = File::create(&lock).map_err(|e| unopened(&lock, e.to_string()))?;
        let name = lock.display();
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => format!(
                "{name} is held by another relayer: stop it, or give this one another \
                 state.db"
            ),
            TryLockError::Error(e) => format!("{name} cannot be locked: {e}"),
        })?;
        let mut conn = Connection::open(db).map_err(|e| unopened(db, e.to_string()))?;
        let tables: u64 =
            conn.query_row("SELECT count(*) FROM sqlite_master", [], first)?;
        if tables == 0 {
            let tx = conn.transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", VERSION)?;
            tx.commit()?;
        } else {
            versioned(&conn, db)?;
        }
        Ok(Self {
            db: Mutex::new(conn),
            per_node: config.per_node.clone(),
            per_ip: config.per_ip.clone(),
            loss_hold: config.loss_hold,
            _lock: file,
        })
    }

    /// The nonce of the next send. A new database starts at `mined`.
    pub(crate) fn start_at(&self, mined: u64) -> Result<u64, Error> {
        let db = self.db();
        let next = db
            .query_row("SELECT next FROM nonce", [], first)
            .optional()?;
        if next.is_none() {
            db.execute("INSERT INTO nonce (next) VALUES (?1)", [mined])?;
        }
        Ok(next.unwrap_or(mined))
    }

    /// The nonce of the next send.
    pub(crate) fn next_nonce(&self) -> Result<u64, Error> {
        Ok(self.db().query_row("SELECT next FROM nonce", [], first)?)
    }

    /// The hash of each send in flight.
    pub(crate) fn sends_in_flight(&self, mined: u64) -> Result<BTreeSet<B256>, Error> {
        let sql = format!("SELECT send FROM identities WHERE {IN_FLIGHT}");
        let sends = rows(&self.db(), &sql, [mined], |r| r.get::<_, Vec<u8>>(0))?;
        let hash = |raw: Vec<u8>| Ok(Attempt::read(raw.into(), false)?.hash);
        sends.into_iter().map(hash).collect()
    }

    /// The nonce of each row in flight, and the hashes of all its transactions.
    pub(crate) fn hashes_in_flight(
        &self,
        mined: u64,
    ) -> Result<Vec<(u64, Vec<B256>)>, Error> {
        let sql = format!("SELECT nonce, hashes FROM identities WHERE {IN_FLIGHT}");
        let row = |r: &Row| Ok((r.get(0)?, hashes(r, 1)?));
        rows(&self.db(), &sql, [mined], row)
    }

    /// What the relayer asks of `identity` now. The error names the ledger.
    pub(crate) fn terms(&self, identity: Identity) -> Result<Terms, String> {
        terms(&self.db(), identity).map_err(|e| format!("the ledger: {e}"))
    }

    /// The state of `id`, if it is stored and has not failed.
    #[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
    pub(crate) fn stored(&self, id: B256) -> Result<Option<State>, Refusal> {
        stored(&self.db(), id)
    }

    /// Queue `checked` as `id` in its identity's row, and count its gas. A session batch
    /// counts in its identity's windows, and any batch in its client's.
    ///
    /// Time has passed since the request was checked, so [`admit`] and the identity's
    /// terms are asked again, in the transaction that writes the row. Refused when the
    /// row is taken, the debt grew past what the refund repays, the client's IP is held,
    /// or a window has no room.
    #[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
    pub(crate) fn queue(
        &self,
        id: B256,
        checked: &Checked,
        client: Option<ClientKey>,
    ) -> Result<State, Refusal> {
        let tx = serde_json::to_string(&checked.tx).map_err(ledger_failure)?;
        let mut db = self.db();
        let db = db.transaction().map_err(ledger_failure)?;
        if let Some(stored) = admit(&db, id, checked.identity)? {
            return Ok(stored);
        }
        let terms = terms(&db, checked.identity).map_err(ledger_failure)?;
        terms.admit(checked.kind)?;
        if terms.debt > checked.owed {
            return Err(Refusal::DebtOwed { debt: terms.debt });
        }
        let now: u64 = db
            .query_row("SELECT unixepoch()", [], first)
            .map_err(ledger_failure)?;
        let client = client.map(|c| c.to_string());
        if let Some(client) = &client {
            unheld(&db, client, checked.identity, now)?;
        }
        let gas = checked.tx.gas.unwrap_or_default();
        // What an earlier attempt of this id counted stays spent.
        let forget = "DELETE FROM counted WHERE id = ?1";
        db.execute(forget, [&id[..]]).map_err(ledger_failure)?;
        if checked.kind.windowed() {
            let (platform, id_node) = checked.identity;
            let key = format!("{platform}:{id_node}");
            count(&db, id, (&key, NODE_GAS), &self.per_node, gas, now)?;
        }
        if let (Some(key), Some(limits)) = (&client, &self.per_ip) {
            count(&db, id, (key, IP_GAS), limits, gas, now)?;
        }
        insert_queued(&db, id, tx, checked, terms.debt, client)
            .map_err(ledger_failure)?;
        db.commit().map_err(ledger_failure)?;
        Ok(State::Queued)
    }

    /// Queue `tx`, the second step of `id`, for `ready_at`, on what `id`'s refund keeps
    /// for it: its fees are bounded as it is sent. One still queued is replaced, as its
    /// batch may land again at another time; one that was sent or failed stays.
    pub(crate) fn queue_second(
        &self,
        id: B256,
        tx: &TransactionRequest,
        ready_at: u64,
    ) -> Result<(), Error> {
        self.db().execute(
            "INSERT OR REPLACE INTO identities (platform, id_node, step, id, wallet, tx, \
             net, l1, owed, surcharge, reserved, repay, deadline, not_before, \
             retry_until, status) \
             SELECT platform, id_node, 1, ?2, wallet, ?3, reserved, zeroblob(32), \
             zeroblob(32), zeroblob(32), zeroblob(32), 0, ?4, ?5, ?5 + ?6, 'queued' \
             FROM identities \
             WHERE id = ?1 AND NOT EXISTS \
             (SELECT 1 FROM identities WHERE id = ?2 AND status != 'queued')",
            params![
                &id[..],
                &second(id)[..],
                serde_json::to_string(tx)?,
                i64::MAX, // `executeRoot` has no deadline
                ready_at,
                STEP_WAIT.as_secs()
            ],
        )?;
        Ok(())
    }

    /// Put off `id`, a queued second step, by [`STEP_PAUSE`], while it may wait at `now`.
    /// From then on it goes after the batches, and [`Self::queue`] may replace it. False
    /// once its time is over, and for a batch.
    pub(crate) fn put_off(&self, id: B256, now: u64) -> Result<bool, Error> {
        let sql = "UPDATE identities SET waits = 1, \
                   not_before = min(?2 + ?3, retry_until) \
                   WHERE id = ?1 AND ?2 < retry_until";
        let at = params![&id[..], now, STEP_PAUSE.as_secs()];
        Ok(self.db().execute(sql, at)? == 1)
    }

    /// The next request to send at `now`: a second step that is ready and was not put off,
    /// then the oldest batch, then the oldest step.
    pub(crate) fn queued(&self, now: u64) -> Result<Option<Queued>, Error> {
        let sql = format!(
            "SELECT id, tx, deadline, wallet, {REFUND} FROM identities \
             WHERE status = 'queued' AND not_before <= ?1 \
             ORDER BY step > waits DESC, step, rowid LIMIT 1"
        );
        let row = |r: &Row| {
            Ok(Queued {
                id: b256(r, 0)?,
                tx: r.get(1)?,
                deadline: r.get(2)?,
                wallet: address(r, 3)?,
                refund: refund(r, 4)?,
            })
        };
        Ok(self.db().query_row(&sql, [now], row).optional()?)
    }

    /// The requests in flight when `mined` transactions of the key are mined.
    pub(crate) fn in_flight(&self, mined: u64) -> Result<Vec<InFlight>, Error> {
        let sql =
            format!("SELECT id, deadline, {REFUND} FROM identities WHERE {IN_FLIGHT}");
        let row = |r: &Row| {
            Ok(InFlight {
                id: b256(r, 0)?,
                deadline: r.get(1)?,
                refund: refund(r, 2)?,
            })
        };
        rows(&self.db(), &sql, [mined], row)
    }

    /// The requests that landed and are not charged yet: id and `R - value`.
    pub(crate) fn uncharged(&self) -> Result<Vec<(B256, U256)>, Error> {
        let sql = format!("SELECT id, net FROM identities WHERE {UNCHARGED}");
        rows(&self.db(), &sql, [], |r| Ok((b256(r, 0)?, u256(r, 1)?)))
    }

    /// What was signed for `id`, once it was sent.
    pub(crate) fn sent(&self, id: B256) -> Result<Option<Sent>, Error> {
        let sql = "SELECT nonce, hashes, send, cancel, signed_at, pinned, wallet, \
                   reserved, step FROM identities WHERE id = ?1 AND send IS NOT NULL";
        let row = |r: &Row| {
            Ok(Sent {
                nonce: r.get(0)?,
                hashes: hashes(r, 1)?,
                send: r.get::<_, Vec<u8>>(2)?.into(),
                cancel: r.get::<_, Option<Vec<u8>>>(3)?.map(Into::into),
                signed_at: r.get(4)?,
                pinned: b256(r, 5)?,
                wallet: address(r, 6)?,
                reserved: u256(r, 7)?,
                is_second: r.get(8)?,
            })
        };
        Ok(self.db().query_row(sql, [&id[..]], row).optional()?)
    }

    /// The nonce `id` was sent at.
    pub(crate) fn nonce(&self, id: B256) -> Result<Option<u64>, Error> {
        let sql = "SELECT nonce FROM identities WHERE id = ?1";
        let nonce = self.db().query_row(sql, [&id[..]], first).optional()?;
        Ok(nonce.flatten())
    }

    /// Whether `id` is charged for its receipt in `block`.
    pub(crate) fn charged_at(&self, id: B256, block: B256) -> Result<bool, Error> {
        let sql = "SELECT count(*) FROM identities \
                   WHERE id = ?1 AND block_hash = ?2 AND loss IS NOT NULL";
        let at = params![&id[..], &block[..]];
        Ok(self.db().query_row(sql, at, first::<u64>)? == 1)
    }

    /// Store the signed `a`, before it is broadcast, and move the next nonce past it.
    /// `worst` is the most it can cost; the row keeps the highest of its transactions.
    /// `head` is the block the send was checked at. False when `id` is gone, replaced by
    /// its identity's next batch meanwhile: `a` must not be sent.
    pub(crate) fn commit(
        &self,
        id: B256,
        a: &Attempt,
        worst: U256,
        head: &Head,
    ) -> Result<bool, Error> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let (raw, worst) = (&a.raw[..], worst.to_be_bytes::<32>());
        if a.cancel {
            let sql = "SELECT hashes FROM identities WHERE id = ?1";
            let mut hashes: Vec<u8> = tx.query_row(sql, [&id[..]], first)?;
            hashes.extend_from_slice(&a.hash[..]);
            tx.execute(
                "UPDATE identities SET cancel = ?2, hashes = ?3, worst = max(worst, ?4) \
                 WHERE id = ?1",
                params![&id[..], raw, hashes, worst],
            )?;
        } else {
            let found = tx.execute(
                "UPDATE identities SET status = 'sent', at = unixepoch(), nonce = ?2, \
                 send = ?3, cancel = NULL, hashes = ?4, signed_at = ?5, pinned = ?6, \
                 worst = ?7 WHERE id = ?1",
                params![
                    &id[..],
                    a.nonce,
                    raw,
                    &a.hash[..],
                    head.time,
                    &head.hash[..],
                    worst
                ],
            )?;
            if found == 0 {
                return Ok(false);
            }
        }
        tx.execute("UPDATE nonce SET next = max(next, ?1)", [a.nonce + 1])?;
        tx.commit()?;
        Ok(true)
    }

    /// Undo [`Self::commit`] of a first send that the node refused: its nonce is free and
    /// its request queued again.
    pub(crate) fn uncommit(&self, a: &Attempt) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let undone = tx.execute(
            "UPDATE identities SET status = 'queued', nonce = NULL, send = NULL, \
             hashes = NULL, signed_at = NULL, pinned = NULL, worst = NULL \
             WHERE hashes = ?1",
            [&a.hash[..]],
        )?;
        if undone != 1 {
            return Err(format!("no row holds send {}", a.hash).into());
        }
        tx.execute("UPDATE nonce SET next = ?1 WHERE next = ?1 + 1", [a.nonce])?;
        Ok(tx.commit()?)
    }

    /// Put `id` in flight without a receipt or a charge, as after a reorg. False when it
    /// already was.
    pub(crate) fn back_in_flight(&self, id: B256) -> Result<bool, Error> {
        self.set_state(id, State::Sent, None, None)
    }

    /// Record `id`'s receipt, of its send or of a cancel. `charge` is `None` while it is
    /// not known.
    pub(crate) fn land(
        &self,
        id: B256,
        cancel: bool,
        receipt: &AnyTransactionReceipt,
        charge: Option<Charge>,
    ) -> Result<(), Error> {
        let to = match cancel {
            true => State::Cancelled,
            false => State::Included,
        };
        self.set_state(id, to, Some((receipt, charge)), None)
            .map(drop)
    }

    /// Fail `id`, which sent nothing: its gas goes back to its windows.
    pub(crate) fn fail(&self, id: B256, refusal: &Refusal) -> Result<(), Error> {
        self.set_state(id, State::Failed, None, Some(refusal))
            .map(drop)
    }

    /// Move `id` to the state `to`. The receipt, charge and failure given replace the
    /// ones stored, so leaving them out takes them back. False when it was in that state
    /// already, or is gone.
    fn set_state(
        &self,
        id: B256,
        to: State,
        receipt: Option<(&AnyTransactionReceipt, Option<Charge>)>,
        failed: Option<&Refusal>,
    ) -> Result<bool, Error> {
        let (receipt, charge) = receipt.unzip();
        let block = receipt.map(|r| r.block_number.unwrap_or_default());
        let hash = receipt.and_then(|r| r.block_hash.map(|h| h.0));
        let (failure, detail) = failed.map(encode_failure).unzip();
        let reverted = receipt.map(|r| !r.status());
        let mut db = self.db();
        let db = db.transaction()?;
        let sql = "SELECT status FROM identities WHERE id = ?1";
        let was = db.query_row(sql, [&id[..]], |r| state(r, 0)).optional()?;
        let Some(was) = was else {
            return Ok(false);
        };
        db.execute(
            "UPDATE identities SET at = iif(status = ?2, at, unixepoch()), status = ?2, \
             done = 0, block = ?3, reverted = ?4, failure = ?5, detail = ?6, \
             block_hash = ?7 WHERE id = ?1",
            params![&id[..], to.text(), block, reverted, failure, detail, hash],
        )?;
        self.book(&db, id, charge.flatten())?;
        if failed.is_some() {
            release(&db, id)?;
        }
        db.commit()?;
        Ok(was != to)
    }

    /// Charge `id` the most it can have cost, as its receipt does not parse. That leaves
    /// out the value sent along: a wallet that the contracts vouch for does not lose it.
    /// The request fails as `Node`, unless a receipt was recorded before.
    pub(crate) fn charge_worst(&self, id: B256, e: &Error) -> Result<(), Error> {
        let unread = Refusal::Node(format!("its receipt does not parse: {e}"));
        let (failure, detail) = encode_failure(&unread);
        let mut db = self.db();
        let db = db.transaction()?;
        let sql = "SELECT worst FROM identities WHERE id = ?1";
        let worst = db.query_row(sql, [&id[..]], |r| u256(r, 0))?;
        db.execute(
            "UPDATE identities SET at = unixepoch(), \
             status = iif(block IS NULL, 'failed', status), \
             failure = iif(block IS NULL, ?2, failure), \
             detail = iif(block IS NULL, ?3, detail) WHERE id = ?1",
            params![&id[..], failure, detail],
        )?;
        let charge = Charge::unattributed(worst);
        self.book(&db, id, Some(charge))?;
        Ok(db.commit()?)
    }

    /// Book `charge` for `id` in place of the one booked before: the old one's effect is
    /// taken back as the new one's is added. An unpaid charge holds its client's IP, and
    /// any other releases it. Without a charge the hold stays.
    ///
    /// Without a refund, or while it is not known, `id`'s second step is not to be sent:
    /// one still queued is dropped. A batch that then repays queues it again.
    fn book(
        &self,
        db: &Connection,
        id: B256,
        charge: Option<Charge>,
    ) -> Result<(), Error> {
        let sql = format!(
            "SELECT {CHARGE}, owed, repay, platform, id_node, client_key \
             FROM identities WHERE id = ?1"
        );
        let row = |r: &Row| {
            let node = (b256(r, 7)?, b256(r, 8)?);
            Ok((booked(r, 0)?, u256(r, 5)?, r.get(6)?, node, r.get(9)?))
        };
        let (old, owed, repay, node, client): (_, _, bool, _, Option<String>) =
            db.query_row(&sql, [&id[..]], row)?;
        if charge.is_none_or(|c| c.refunded.is_zero()) {
            let sql = "DELETE FROM identities WHERE id = ?1 AND status = 'queued'";
            db.execute(sql, [&second(id)[..]])?;
        }
        if old.is_none() && charge.is_none() {
            return Ok(());
        }
        let effect =
            |c: Option<Charge>| c.map(|c| c.effect(owed, repay)).unwrap_or_default();
        let (old, new) = (effect(old), effect(charge));
        let debt = book_node(db, node, &old, &new)?;
        book_ledger(db, &old, &new, debt)?;
        match (client, charge) {
            (Some(client), Some(c)) if c.unpaid => {
                hold_client(db, id, &client, self.loss_hold)?;
            }
            (_, Some(_)) => unhold_client(db, id)?,
            _ => {}
        }
        Ok(store_charge(db, id, charge)?)
    }

    /// Drop what is done: charged rows `lag` blocks after their receipt, failed ones after
    /// [`FAILED_KEPT`], and the windows and holds that ended. A batch's row stays, `done`,
    /// as long as its second step's, for [`Self::report`].
    pub(crate) fn prune(&self, head: &Head, lag: u64) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE identities SET done = 1 \
             WHERE (loss IS NOT NULL AND block + ?1 <= ?2) \
             OR (status = 'failed' AND at <= unixepoch() - ?3)",
            params![lag, head.number, FAILED_KEPT.as_secs()],
        )?;
        tx.execute(
            "DELETE FROM identities WHERE done AND NOT EXISTS \
             (SELECT 1 FROM identities s WHERE s.platform = identities.platform \
             AND s.id_node = identities.id_node AND s.step > identities.step \
             AND NOT s.done)",
            [],
        )?;
        for table in ["windows", "counted"] {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE window_start + window_secs <= unixepoch()"
                ),
                [],
            )?;
        }
        tx.execute("DELETE FROM ip_holds WHERE until <= unixepoch()", [])?;
        Ok(tx.commit()?)
    }

    /// The status of `id`, its transactions and its second step, if it is stored.
    pub(crate) fn report(&self, id: B256) -> Result<Option<Report>, Error> {
        let Some(mut report) = self.report_row(id)? else {
            return Ok(None);
        };
        if let Some(step) = self.report_row(second(id))? {
            report.root = Some(Root::Step(Box::new(step)));
        }
        Ok(Some(report))
    }

    /// The report of `id`'s own row.
    fn report_row(&self, id: B256) -> Result<Option<Report>, Error> {
        let sql = "SELECT status, block, reverted, failure, detail, hashes, \
                   reserved > zeroblob(32), loss IS NULL AND status != 'failed' \
                   FROM identities WHERE id = ?1";
        let row = |r: &Row| {
            let status = match state(r, 0)? {
                State::Queued => Status::Queued,
                State::Sent => Status::Sent,
                State::Included => Status::Included {
                    block: r.get(1)?,
                    reverted: r.get(2)?,
                },
                State::Cancelled => Status::Cancelled,
                State::Failed => {
                    Status::Failed(decode_failure(&r.get::<_, String>(3)?, r.get(4)?))
                }
            };
            Ok(Report {
                status,
                tx_hashes: hashes(r, 5)?,
                root: match (r.get(6)?, r.get(7)?) {
                    (false, _) => None,
                    (true, true) => Some(Root::Waiting),
                    (true, false) => Some(Root::Skipped),
                },
            })
        };
        Ok(self.db().query_row(sql, [&id[..]], row).optional()?)
    }

    /// How many seconds the oldest queued or sent request has been in that state.
    pub(crate) fn oldest_in_flight(&self) -> Result<Option<u64>, Error> {
        let sql = "SELECT max(0, unixepoch() - min(at)) FROM identities \
                   WHERE status IN ('queued', 'sent')";
        Ok(self.db().query_row(sql, [], first)?)
    }

    /// What all identities owe.
    pub(crate) fn debt(&self) -> Result<U256, Error> {
        debt(&self.db())
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Check that the database at `db` has the schema version [`VERSION`].
pub(crate) fn versioned(conn: &Connection, db: &Path) -> Result<(), Error> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], first)?;
    if version != VERSION {
        let old = format!(
            "{} has schema version {version}, not {VERSION}",
            db.display()
        );
        return Err(format!("{old}: start on a fresh database file").into());
    }
    Ok(())
}

/// What the relayer asks of `identity` now.
fn terms(db: &Connection, (platform, id_node): Identity) -> rusqlite::Result<Terms> {
    let (spent, repaid) = ledger(db)?;
    let sql =
        "SELECT debt, failed_repays > 0 FROM nodes WHERE platform = ?1 AND id_node = ?2";
    let node = |r: &Row| Ok((u256(r, 0)?, r.get(1)?));
    let node = db
        .query_row(sql, [&platform[..], &id_node[..]], node)
        .optional()?;
    let (debt, repay_failed) = node.unwrap_or_default();
    Ok(Terms {
        debt,
        repay_failed,
        surcharging: spent > repaid,
    })
}

/// The totals spent and repaid.
pub(crate) fn ledger(db: &Connection) -> rusqlite::Result<(U256, U256)> {
    let sql = "SELECT spent, repaid FROM ledger";
    db.query_row(sql, [], |r| Ok((u256(r, 0)?, u256(r, 1)?)))
}

/// The total of the identities' debts.
pub(crate) fn debt(db: &Connection) -> Result<U256, Error> {
    Ok(db.query_row("SELECT debt FROM ledger", [], |r| u256(r, 0))?)
}

/// The state of `id`, if it is stored and has not failed.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn stored(db: &Connection, id: B256) -> Result<Option<State>, Refusal> {
    let sql = "SELECT status FROM identities WHERE id = ?1";
    let found = db.query_row(sql, [&id[..]], |r| state(r, 0)).optional();
    Ok(found
        .map_err(ledger_failure)?
        .filter(|s| *s != State::Failed))
}

/// Check that `identity`'s rows are free for `id`: there are none, or failed or done
/// ones, or a second step that was put off. `IdentityBusy` with the batch's id when
/// another request has one. When `id` itself is stored, its state.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn admit(
    db: &Connection,
    id: B256,
    (platform, id_node): Identity,
) -> Result<Option<State>, Refusal> {
    if let Some(stored) = stored(db, id)? {
        return Ok(Some(stored));
    }
    let sql = "SELECT b.id FROM identities b JOIN identities s \
               USING (platform, id_node) WHERE platform = ?1 AND id_node = ?2 \
               AND s.status != 'failed' AND NOT s.done \
               AND NOT (s.status = 'queued' AND s.waits) ORDER BY b.step LIMIT 1";
    let found = db.query_row(sql, [&platform[..], &id_node[..]], |r| b256(r, 0));
    match found.optional().map_err(ledger_failure)? {
        Some(id) => Err(Refusal::IdentityBusy { id }),
        None => Ok(None),
    }
}

/// `ClientHeld` while `client`'s IP is held, unless `identity` ever repaid.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn unheld(
    db: &Connection,
    client: &str,
    (platform, id_node): Identity,
    now: u64,
) -> Result<(), Refusal> {
    let sql = "SELECT max(until) FROM ip_holds WHERE client_key = ?1 AND until > ?2";
    let held = db.query_row(sql, params![client, now], first::<Option<u64>>);
    let sql = "SELECT repays > 0 FROM nodes WHERE platform = ?1 AND id_node = ?2";
    let repaid = db.query_row(sql, [&platform[..], &id_node[..]], first::<bool>);
    let repaid = repaid.optional().map_err(ledger_failure)?.unwrap_or(false);
    match held.map_err(ledger_failure)?.filter(|_| !repaid) {
        Some(until) => Err(Refusal::ClientHeld { until }),
        None => Ok(()),
    }
}

/// Write the queued row in place of the identity's rows, which [`admit`] found free.
fn insert_queued(
    db: &Connection,
    id: B256,
    tx: String,
    checked: &Checked,
    owed: U256,
    client: Option<String>,
) -> rusqlite::Result<()> {
    let (platform, id_node) = checked.identity;
    let row = params![
        &platform[..],
        &id_node[..],
        &id[..],
        &checked.wallet[..],
        tx,
        word(checked.net),
        word(checked.l1_fee_bound),
        checked.deadline,
        word(owed),
        word(checked.surcharge),
        !owed.is_zero(),
        client,
        word(checked.reserved)
    ];
    let sql = "DELETE FROM identities WHERE platform = ?1 AND id_node = ?2";
    db.execute(sql, [&platform[..], &id_node[..]])?;
    db.execute(
        "INSERT INTO identities (platform, id_node, id, wallet, tx, net, l1, \
         deadline, owed, surcharge, repay, client_key, reserved, status) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'queued')",
        row,
    )?;
    Ok(())
}

/// Count `gas` in each of `key`'s windows that is open at `now`, and note it for
/// [`release`]. `WindowFull` when one has no room.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn count(
    db: &Connection,
    id: B256,
    (key, dimension): (&str, &str),
    limits: &WindowLimits,
    gas: u64,
    now: u64,
) -> Result<(), Refusal> {
    for w in limits.at(now) {
        let at = params![key, dimension, w.secs, w.start];
        let sql = "SELECT units FROM windows WHERE client_key = ?1 AND dimension = ?2 \
                   AND window_secs = ?3 AND window_start = ?4";
        let used = db
            .query_row(sql, at, first::<u64>)
            .optional()
            .map_err(ledger_failure)?;
        if !w.fits(used.unwrap_or(0), gas) {
            return Err(Refusal::WindowFull { until: w.end() });
        }
        db.execute(
            "INSERT INTO windows (client_key, dimension, window_secs, window_start, units) \
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (client_key, dimension, window_secs, \
             window_start) DO UPDATE SET units = units + excluded.units",
            params![key, dimension, w.secs, w.start, gas],
        )
        .map_err(ledger_failure)?;
        db.execute(
            "INSERT INTO counted (id, client_key, dimension, window_secs, window_start, \
             units) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![&id[..], key, dimension, w.secs, w.start, gas],
        )
        .map_err(ledger_failure)?;
    }
    Ok(())
}

/// Take back the gas that [`count`] counted for `id`.
fn release(db: &Connection, id: B256) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE windows SET units = max(windows.units - c.units, 0) FROM counted c \
         WHERE c.id = ?1 AND windows.client_key = c.client_key \
         AND windows.dimension = c.dimension AND windows.window_secs = c.window_secs \
         AND windows.window_start = c.window_start",
        [&id[..]],
    )?;
    db.execute("DELETE FROM counted WHERE id = ?1", [&id[..]])?;
    Ok(())
}

/// Move `node`'s debt and counts from `old`'s effect to `new`'s. Returns its debt before
/// and after.
fn book_node(
    db: &Connection,
    (platform, id_node): Identity,
    old: &Effect,
    new: &Effect,
) -> rusqlite::Result<(U256, U256)> {
    let node = [&platform[..], &id_node[..]];
    db.execute(
        "INSERT OR IGNORE INTO nodes (platform, id_node, debt) \
         VALUES (?1, ?2, zeroblob(32))",
        node,
    )?;
    let sql = "SELECT debt FROM nodes WHERE platform = ?1 AND id_node = ?2";
    let was = db.query_row(sql, node, |r| u256(r, 0))?;
    let debt = rebook(was, (old.raised, old.cleared), (new.raised, new.cleared));
    db.execute(
        "UPDATE nodes SET debt = ?3, repays = repays + ?4, \
         failed_repays = failed_repays + ?5 WHERE platform = ?1 AND id_node = ?2",
        params![
            &platform[..],
            &id_node[..],
            word(debt),
            new.repays - old.repays,
            new.failed_repays - old.failed_repays
        ],
    )?;
    Ok((was, debt))
}

/// Move the totals from `old`'s effect to `new`'s, and the total debt by an identity's
/// move from `was` to `now`.
fn book_ledger(
    db: &Connection,
    old: &Effect,
    new: &Effect,
    (was, now): (U256, U256),
) -> Result<(), Error> {
    let ((spent, repaid), total) = (ledger(db)?, debt(db)?);
    let none = U256::ZERO;
    db.execute(
        "UPDATE ledger SET spent = ?1, repaid = ?2, debt = ?3",
        [
            word(rebook(spent, (old.spent, none), (new.spent, none))),
            word(rebook(repaid, (old.repaid, none), (new.repaid, none))),
            word(total.saturating_add(now).saturating_sub(was)),
        ],
    )?;
    Ok(())
}

/// `value` with the old rise and fall taken back, and the new ones applied.
fn rebook(
    value: U256,
    (old_up, old_down): (U256, U256),
    (up, down): (U256, U256),
) -> U256 {
    let value = value.saturating_add(old_down).saturating_add(up);
    value.saturating_sub(old_up.saturating_add(down))
}

/// Hold `client`'s IP for `loss_hold` from `id`'s first unpaid charge. Booking one again
/// does not extend it.
fn hold_client(
    db: &Connection,
    id: B256,
    client: &str,
    loss_hold: Duration,
) -> rusqlite::Result<()> {
    let until: u64 = db.query_row(
        "UPDATE identities SET held_until = coalesce(held_until, unixepoch() + ?2) \
         WHERE id = ?1 RETURNING held_until",
        params![&id[..], loss_hold.as_secs()],
        first,
    )?;
    db.execute(
        "INSERT INTO ip_holds (id, client_key, until) VALUES (?1, ?2, ?3) \
         ON CONFLICT (id) DO UPDATE SET until = max(until, excluded.until)",
        params![&id[..], client, until],
    )?;
    Ok(())
}

/// Release `id`'s hold. `held_until` stays, for the next unpaid charge of the row.
fn unhold_client(db: &Connection, id: B256) -> rusqlite::Result<()> {
    db.execute("DELETE FROM ip_holds WHERE id = ?1", [&id[..]])
        .map(drop)
}

/// Write `charge` in the [`CHARGE`] columns; NULL in all of them for none.
fn store_charge(
    db: &Connection,
    id: B256,
    charge: Option<Charge>,
) -> rusqlite::Result<()> {
    db.execute(
        &format!("UPDATE identities SET ({CHARGE}) = (?2, ?3, ?4, ?5, ?6) WHERE id = ?1"),
        params![
            &id[..],
            charge.map(|c| word(c.spent)),
            charge.map(|c| word(c.refunded)),
            charge.map(|c| word(c.loss)),
            charge.map(|c| c.unpaid),
            charge.map(|c| c.unattributed)
        ],
    )?;
    Ok(())
}

/// How many rows have each status, reverted batches apart, and how many landed ones are
/// not charged yet.
pub(crate) fn counts(db: &Connection) -> Result<(BTreeMap<String, u64>, u64), Error> {
    let sql = "SELECT CASE WHEN reverted THEN 'reverted' ELSE status END, count(*) \
               FROM identities GROUP BY 1";
    let statuses = rows(db, sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let sql = format!("SELECT count(*) FROM identities WHERE {UNCHARGED}");
    let pending = db.query_row(&sql, [], first)?;
    Ok((statuses.into_iter().collect(), pending))
}

/// A failure as stored: its name and its fields. A node error's text is redacted.
fn encode_failure(refusal: &Refusal) -> (&'static str, Vec<u8>) {
    let words = |a: &U256, b: &U256| [word(*a), word(*b)].concat();
    let detail = match refusal {
        Refusal::Reverted { data, .. } => data.to_vec(),
        Refusal::RefundTooLow { refund, required } => words(refund, required),
        Refusal::RelayerUnderfunded { balance, required } => words(balance, required),
        Refusal::UnsupportedRelease { version } => word(U256::from(*version)).to_vec(),
        Refusal::Node(e) => logs::redact(e).into_bytes(),
        _ => vec![],
    };
    (refusal.name(), detail)
}

/// The failure that [`encode_failure`] stored. It knows the ones a send can fail for.
fn decode_failure(name: &str, detail: Option<Vec<u8>>) -> Refusal {
    let detail = detail.unwrap_or_default();
    let word =
        |i: usize| U256::from_be_slice(detail.get(i * 32..i * 32 + 32).unwrap_or(&[]));
    let (first, second) = (word(0), word(1));
    match name {
        "Reverted" => reverted(detail.into()),
        "RefundTooLow" => Refusal::RefundTooLow {
            refund: first,
            required: second,
        },
        "RelayerUnderfunded" => Refusal::RelayerUnderfunded {
            balance: first,
            required: second,
        },
        "UnsupportedRelease" => Refusal::UnsupportedRelease {
            version: first.saturating_to(),
        },
        "UnknownWallet" => Refusal::UnknownWallet,
        "Node" => Refusal::Node(String::from_utf8_lossy(&detail).into()),
        "Expired" => Refusal::Expired,
        other => Refusal::Node(format!("a failure stored as {other}")),
    }
}

/// The columns that [`refund`] reads.
const REFUND: &str = "net, l1, owed, surcharge, reserved";

/// The refund in the [`REFUND`] columns, from column `i`.
fn refund(row: &Row, i: usize) -> rusqlite::Result<Refund> {
    let net = u256(row, i)?;
    let kept = [u256(row, i + 2)?, u256(row, i + 3)?, u256(row, i + 4)?];
    Ok(Refund {
        net,
        for_send: kept.into_iter().fold(net, U256::saturating_sub),
        l1_bound: u256(row, i + 1)?,
    })
}

/// The columns of a row's charge, all NULL until it is booked.
const CHARGE: &str = "spent, refunded, loss, unpaid, unattributed";

/// The charge in the [`CHARGE`] columns, from column `i`.
fn booked(row: &Row, i: usize) -> rusqlite::Result<Option<Charge>> {
    let Some(unpaid) = row.get::<_, Option<bool>>(i + 3)? else {
        return Ok(None);
    };
    Ok(Some(Charge {
        spent: u256(row, i)?,
        refunded: u256(row, i + 1)?,
        loss: u256(row, i + 2)?,
        unpaid,
        unattributed: row.get(i + 4)?,
    }))
}

pub(crate) fn rows<T>(
    db: &Connection,
    sql: &str,
    params: impl Params,
    row: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>, Error> {
    let mut statement = db.prepare(sql)?;
    let rows = statement.query_map(params, row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn first<T: rusqlite::types::FromSql>(row: &Row) -> rusqlite::Result<T> {
    row.get(0)
}

fn address(row: &Row, i: usize) -> rusqlite::Result<Address> {
    Ok(Address::from_slice(&row.get::<_, Vec<u8>>(i)?))
}

fn b256(row: &Row, i: usize) -> rusqlite::Result<B256> {
    Ok(B256::from_slice(&row.get::<_, Vec<u8>>(i)?))
}

fn state(row: &Row, i: usize) -> rusqlite::Result<State> {
    Ok(match &row.get::<_, String>(i)?[..] {
        "queued" => State::Queued,
        "sent" => State::Sent,
        "included" => State::Included,
        "cancelled" => State::Cancelled,
        _ => State::Failed,
    })
}

/// The hashes stored one after another in column `i`; none when it is NULL.
fn hashes(row: &Row, i: usize) -> rusqlite::Result<Vec<B256>> {
    let stored = row.get::<_, Option<Vec<u8>>>(i)?.unwrap_or_default();
    Ok(stored.chunks(32).map(B256::from_slice).collect())
}

pub(crate) fn u256(row: &Row, i: usize) -> rusqlite::Result<U256> {
    Ok(U256::from_be_slice(&row.get::<_, Vec<u8>>(i)?))
}

/// `value` as stored: 32 bytes, big-endian.
fn word(value: U256) -> [u8; 32] {
    value.to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_failure_is_stored_without_the_rpc_url() {
        let url = "https://user:pw0rd@node.example/v2/s3cr3tk3y?key=qu3ry";
        crate::logs::install(Some(url), None);
        let text = format!("error sending request for url ({url})");
        let (_, detail) = encode_failure(&Refusal::Node(text));
        let detail = String::from_utf8(detail).unwrap();
        for secret in ["pw0rd", "s3cr3tk3y", "qu3ry"] {
            assert!(!detail.contains(secret), "{detail}");
        }
    }

    #[test]
    fn a_stored_failure_reads_back_as_stored() {
        let (one, two) = (U256::from(1), U256::from(2));
        let stored = [
            reverted(Bytes::from_static(&[1, 2, 3, 4])),
            Refusal::RefundTooLow {
                refund: one,
                required: two,
            },
            Refusal::RelayerUnderfunded {
                balance: one,
                required: two,
            },
            Refusal::UnsupportedRelease { version: 7 },
            Refusal::UnknownWallet,
            Refusal::Node("a node error".into()),
            Refusal::Expired,
        ];
        for refusal in stored {
            let (name, detail) = encode_failure(&refusal);
            let read = decode_failure(name, Some(detail));
            assert_eq!(format!("{read:?}"), format!("{refusal:?}"));
        }
        let unknown = decode_failure("Unknown", None);
        assert!(matches!(unknown, Refusal::Node(_)), "{unknown:?}");
    }
}
