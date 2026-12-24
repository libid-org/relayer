//! The ledger: one SQLite row per genesis identity, holding its request, its signed
//! send and cancels, and what it cost and repaid; the key's next nonce; the
//! identities' debts; and the windows and holds that bound what is sponsored.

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
        Address,
        Bytes,
        B256,
        U256,
    },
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

/// How long a failed request stays readable, unless its identity's next request
/// replaces it.
const FAILED_KEPT: Duration = Duration::from_secs(3600);

/// The windows of an identity's session batches' gas.
const NODE_GAS: &str = "node-gas";

/// The windows of a client IP's batches' gas.
const IP_GAS: &str = "ip-gas";

/// The schema version, `PRAGMA user_version`, a database must have.
const VERSION: i32 = 12;

/// The tables, created in a new database.
const SCHEMA: &str = include_str!("schema.sql");

/// A landed row whose charge is not yet booked.
const UNCHARGED: &str = "status IN ('included', 'cancelled') AND loss IS NULL";

/// A row in flight at the key's mined count `?1`: sent, or ended at a nonce the count
/// no longer covers.
const IN_FLIGHT: &str =
    "status = 'sent' OR (status IN ('included', 'cancelled') AND nonce >= ?1)";

/// What a request's refund pays for.
#[derive(Clone, Copy)]
pub(crate) struct Refund {
    /// `R - value`: all it pays the relayer.
    pub(crate) net: U256,
    /// What of `net` pays for the send: less the debt it repays and the surcharge.
    pub(crate) for_send: U256,
    /// The L1 fee bound the request was checked at.
    pub(crate) l1_bound: U256,
}

/// A queued request.
pub(crate) struct Queued {
    pub(crate) id: B256,
    /// Its transaction, as JSON.
    pub(crate) tx: String,
    pub(crate) wallet: Address,
    pub(crate) deadline: u64,
    pub(crate) refund: Refund,
}

/// A request in flight.
pub(crate) struct InFlight {
    pub(crate) id: B256,
    pub(crate) deadline: u64,
    pub(crate) refund: Refund,
}

/// What a landed transaction of a row cost the relayer and repaid it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Charge {
    /// Its gas and L1 fee, with the value fronted when its refund was skipped.
    pub(crate) spent: U256,
    /// R less the value its send fronted when its refund landed, else 0.
    pub(crate) refunded: U256,
    /// What of it its identity owes: `spent - refunded`, or 0 for the relayer's own.
    pub(crate) loss: U256,
    /// Its send landed, reverted or not, with no refund since the send's pinned block.
    pub(crate) unpaid: bool,
    /// The relayer cannot tell what landed: the debt its row was admitted to repay is
    /// taken as repaid.
    pub(crate) unattributed: bool,
}

impl Charge {
    /// A charge its identity owes.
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

    /// A charge the relayer bears, an unrefunded or unread cancel's: the ledger's spent
    /// alone.
    pub(crate) fn borne(spent: U256) -> Self {
        Self {
            spent,
            ..Self::default()
        }
    }

    /// A charge the relayer bears as it cannot tell what landed, which clears the debt
    /// its row was admitted to repay.
    pub(crate) fn unattributed(spent: U256) -> Self {
        Self {
            unattributed: true,
            ..Self::borne(spent)
        }
    }

    /// What it books for a row that owed `owed`, a repay when `repay`.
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

/// What a row's charge adds to the ledger and to its identity.
#[derive(Debug, Default)]
struct Effect {
    /// To the ledger's spent.
    spent: U256,
    /// To the ledger's repaid.
    repaid: U256,
    /// To its identity's debt.
    raised: U256,
    /// From its identity's debt.
    cleared: U256,
    /// To its identity's count of refunded rows.
    repays: i64,
    /// To its identity's count of repays that ran unpaid.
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
    /// The text it is stored and answered as.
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
    /// Replaced by a cancel that landed; not queued again.
    Cancelled,
    /// Refused before or at its first broadcast, or charged at its worst as `Node` when
    /// its receipt did not parse.
    Failed(Refusal),
}

/// A request's status and its transactions in the order they were signed.
#[derive(Debug)]
pub struct Report {
    /// Where the request stands.
    pub status: Status,
    /// Its send, then its cancels.
    pub tx_hashes: Vec<B256>,
}

/// A signed transaction, committed at its nonce before it is broadcast.
pub(crate) struct Attempt {
    pub(crate) hash: B256,
    pub(crate) nonce: u64,
    pub(crate) cancel: bool,
    pub(crate) raw: Bytes,
}

impl Attempt {
    /// The stored `raw`, a cancel when `cancel`.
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

/// A row's signed transactions.
pub(crate) struct Sent {
    pub(crate) nonce: u64,
    /// The send's, then each cancel's.
    pub(crate) hashes: Vec<B256>,
    pub(crate) send: Bytes,
    /// The last cancel signed.
    pub(crate) cancel: Option<Bytes>,
    /// The time of the block the send was signed at.
    pub(crate) signed_at: u64,
    /// The hash of that block.
    pub(crate) pinned: B256,
}

impl Sent {
    /// The last transaction signed: the last cancel, or the send.
    pub(crate) fn last(&self) -> Result<Attempt, Error> {
        match &self.cancel {
            Some(cancel) => Attempt::read(cancel.clone(), true),
            None => Attempt::read(self.send.clone(), false),
        }
    }
}

/// The ledger's database, locked while it is open.
pub(crate) struct Ledger {
    db: Mutex<Connection>,
    /// The gas windows of an identity's session batches.
    per_node: WindowLimits,
    /// The gas windows of a client IP's batches.
    per_ip: Option<WindowLimits>,
    /// How long an unpaid charge holds its client's IP.
    loss_hold: Duration,
    _lock: File,
}

impl Ledger {
    /// Lock and open the database at `db`, creating its tables when it is new.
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

    /// The next nonce: `mined`, stored, in a new database.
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

    /// The next nonce to sign at.
    pub(crate) fn next_nonce(&self) -> Result<u64, Error> {
        Ok(self.db().query_row("SELECT next FROM nonce", [], first)?)
    }

    /// The hashes of the sends in flight at the mined count.
    pub(crate) fn sends_in_flight(&self, mined: u64) -> Result<BTreeSet<B256>, Error> {
        let sql = format!("SELECT send FROM identities WHERE {IN_FLIGHT}");
        let sends = rows(&self.db(), &sql, [mined], |r| r.get::<_, Vec<u8>>(0))?;
        let hash = |raw: Vec<u8>| Ok(Attempt::read(raw.into(), false)?.hash);
        sends.into_iter().map(hash).collect()
    }

    /// The nonce of each row in flight at the mined count, and its transactions' hashes.
    pub(crate) fn hashes_in_flight(
        &self,
        mined: u64,
    ) -> Result<Vec<(u64, Vec<B256>)>, Error> {
        let sql = format!("SELECT nonce, hashes FROM identities WHERE {IN_FLIGHT}");
        let row = |r: &Row| Ok((r.get(0)?, hashes(r, 1)?));
        rows(&self.db(), &sql, [mined], row)
    }

    /// What the relayer asks of `identity` now, or why the ledger did not answer.
    pub(crate) fn terms(&self, identity: Identity) -> Result<Terms, String> {
        terms(&self.db(), identity).map_err(|e| format!("the ledger: {e}"))
    }

    /// `id`'s state when it is stored and has not failed.
    #[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
    pub(crate) fn stored(&self, id: B256) -> Result<Option<State>, Refusal> {
        stored(&self.db(), id)
    }

    /// Store `checked` as `id`, queued in its identity's row owing the identity's debt
    /// as it stands, in one transaction with its gas counted in its windows, unless
    /// [`admit`] now answers for it, its identity's terms refuse it or grew past what it
    /// repays, its client's IP is held
    /// for an identity that never repaid, or a window has no room for its gas: its
    /// identity's for a session batch, its client's for any.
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
        // Counts of an earlier attempt of the same id stay spent.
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

    /// The oldest queued request.
    pub(crate) fn queued(&self) -> Result<Option<Queued>, Error> {
        let sql = format!(
            "SELECT id, tx, deadline, wallet, {REFUND} FROM identities \
             WHERE status = 'queued' ORDER BY rowid LIMIT 1"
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
        Ok(self.db().query_row(&sql, [], row).optional()?)
    }

    /// The requests in flight at the mined count.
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

    /// The [`UNCHARGED`] requests: id, `R - value`.
    pub(crate) fn uncharged(&self) -> Result<Vec<(B256, U256)>, Error> {
        let sql = format!("SELECT id, net FROM identities WHERE {UNCHARGED}");
        rows(&self.db(), &sql, [], |r| Ok((b256(r, 0)?, u256(r, 1)?)))
    }

    /// `id`'s signed transactions, once sent.
    pub(crate) fn sent(&self, id: B256) -> Result<Option<Sent>, Error> {
        let sql =
            "SELECT nonce, hashes, send, cancel, signed_at, pinned FROM identities \
                   WHERE id = ?1 AND send IS NOT NULL";
        let row = |r: &Row| {
            Ok(Sent {
                nonce: r.get(0)?,
                hashes: hashes(r, 1)?,
                send: r.get::<_, Vec<u8>>(2)?.into(),
                cancel: r.get::<_, Option<Vec<u8>>>(3)?.map(Into::into),
                signed_at: r.get(4)?,
                pinned: b256(r, 5)?,
            })
        };
        Ok(self.db().query_row(sql, [&id[..]], row).optional()?)
    }

    /// The nonce `id` was sent at, if it was.
    pub(crate) fn nonce(&self, id: B256) -> Result<Option<u64>, Error> {
        let sql = "SELECT nonce FROM identities WHERE id = ?1";
        let nonce = self.db().query_row(sql, [&id[..]], first).optional()?;
        Ok(nonce.flatten())
    }

    /// `id`'s charge is booked for its receipt in `block`.
    pub(crate) fn charged_at(&self, id: B256, block: B256) -> Result<bool, Error> {
        let sql = "SELECT count(*) FROM identities \
                   WHERE id = ?1 AND block_hash = ?2 AND loss IS NOT NULL";
        let at = params![&id[..], &block[..]];
        Ok(self.db().query_row(sql, at, first::<u64>)? == 1)
    }

    /// Store `a`, signed at `head`, with the row's worst raised to `worst`, and the next
    /// nonce past it, in one transaction; a send marks `id` sent, pinned at `head`.
    pub(crate) fn commit(
        &self,
        id: B256,
        a: &Attempt,
        worst: U256,
        head: &Head,
    ) -> Result<(), Error> {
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
            tx.execute(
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
        }
        tx.execute("UPDATE nonce SET next = max(next, ?1)", [a.nonce + 1])?;
        Ok(tx.commit()?)
    }

    /// Undo [`Self::commit`] of a first send: drop it, free its nonce, queue its row
    /// again.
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

    /// `id` is in flight again, its receipt gone and its charge taken back; false when
    /// it already was.
    pub(crate) fn back_in_flight(&self, id: B256) -> Result<bool, Error> {
        self.set_state(id, State::Sent, None, None)
    }

    /// `id` landed with `receipt`, of its send or of a `cancel`: its `charge`, once
    /// known, is booked in place of the one before.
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
        self.set_state(id, to, Some((receipt, charge)), None)?;
        Ok(())
    }

    /// `id` failed for `refusal` and sent nothing: its windows get its gas back.
    pub(crate) fn fail(&self, id: B256, refusal: &Refusal) -> Result<(), Error> {
        self.set_state(id, State::Failed, None, Some(refusal))?;
        Ok(())
    }

    /// Move `id` to state `to`, with a receipt and its charge booked in place of the one
    /// before, or a failure; the row's time when the state changes, and whether it did.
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
        let was = db.query_row(sql, [&id[..]], |r| state(r, 0))?;
        db.execute(
            "UPDATE identities SET at = iif(status = ?2, at, unixepoch()), status = ?2, \
             block = ?3, reverted = ?4, failure = ?5, detail = ?6, block_hash = ?7 \
             WHERE id = ?1",
            params![&id[..], to.text(), block, reverted, failure, detail, hash],
        )?;
        self.book(&db, id, charge.flatten())?;
        if failed.is_some() {
            release(&db, id)?;
        }
        db.commit()?;
        Ok(was != to)
    }

    /// Charge `id` unattributed at its stored worst, the most its send or a cancel costs
    /// in gas and L1 fee: a landed send to a vouched wallet loses none of the value it
    /// fronts, and a cancel sends none. With no receipt recorded, it fails as `Node`.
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

    /// Book `charge` as `id`'s in place of the one booked before: the [`Effect`] of
    /// the new less the old's on its identity and the ledger, its client's IP held
    /// when it is unpaid and released when it is paid, and the row's charge.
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

    /// Drop what is done: a charged row `receipt_lag_blocks` after its block, a failed
    /// one [`FAILED_KEPT`] after it failed, windows that ended and holds that expired.
    pub(crate) fn prune(
        &self,
        head: &Head,
        receipt_lag_blocks: u64,
    ) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM identities WHERE \
             (loss IS NOT NULL AND block + ?1 <= ?2) \
             OR (status = 'failed' AND at <= unixepoch() - ?3)",
            params![receipt_lag_blocks, head.number, FAILED_KEPT.as_secs()],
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

    /// `id`'s status and its transactions, when it is stored.
    pub(crate) fn report(&self, id: B256) -> Result<Option<Report>, Error> {
        let sql = "SELECT status, block, reverted, failure, detail, hashes \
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
            let tx_hashes = hashes(r, 5)?;
            Ok(Report { status, tx_hashes })
        };
        Ok(self.db().query_row(sql, [&id[..]], row).optional()?)
    }

    /// How long the oldest queued or sent request has stood so, in seconds.
    pub(crate) fn oldest_in_flight(&self) -> Result<Option<u64>, Error> {
        let sql = "SELECT max(0, unixepoch() - min(at)) FROM identities \
                   WHERE status IN ('queued', 'sent')";
        Ok(self.db().query_row(sql, [], first)?)
    }

    /// The identities' losses not yet repaid.
    pub(crate) fn debt(&self) -> Result<U256, Error> {
        debt(&self.db())
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `conn`, the ledger at `db`, has the schema version [`VERSION`].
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

/// What the relayer asks of `identity` in `db` now.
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

/// The ledger's spent and repaid.
pub(crate) fn ledger(db: &Connection) -> rusqlite::Result<(U256, U256)> {
    let sql = "SELECT spent, repaid FROM ledger";
    db.query_row(sql, [], |r| Ok((u256(r, 0)?, u256(r, 1)?)))
}

/// The identities' losses not yet repaid: the ledger's total of their debts.
pub(crate) fn debt(db: &Connection) -> Result<U256, Error> {
    Ok(db.query_row("SELECT debt FROM ledger", [], |r| u256(r, 0))?)
}

/// `id`'s state when it is stored and has not failed.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn stored(db: &Connection, id: B256) -> Result<Option<State>, Refusal> {
    let sql = "SELECT status FROM identities WHERE id = ?1";
    let found = db.query_row(sql, [&id[..]], |r| state(r, 0)).optional();
    Ok(found
        .map_err(ledger_failure)?
        .filter(|s| *s != State::Failed))
}

/// [`stored`], or room for `id` in `identity`'s row: none, or a failed one.
/// `IdentityBusy` while another request of the identity is queued, sent, or charged
/// and not yet dropped.
#[allow(clippy::result_large_err)] // the `Refusal` that `relay` returns
fn admit(
    db: &Connection,
    id: B256,
    (platform, id_node): Identity,
) -> Result<Option<State>, Refusal> {
    if let Some(stored) = stored(db, id)? {
        return Ok(Some(stored));
    }
    let sql = "SELECT id, status FROM identities WHERE platform = ?1 AND id_node = ?2";
    let row = |r: &Row| Ok((b256(r, 0)?, state(r, 1)?));
    let found = db.query_row(sql, [&platform[..], &id_node[..]], row);
    match found.optional().map_err(ledger_failure)? {
        Some((id, state)) if state != State::Failed => Err(Refusal::IdentityBusy { id }),
        _ => Ok(None),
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

/// Store `checked` as `id`, its transaction `tx`, queued in its identity's row, in place
/// of a failed one.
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
        client
    ];
    db.execute(
        "INSERT OR REPLACE INTO identities (platform, id_node, id, wallet, tx, net, l1, \
         deadline, owed, surcharge, repay, client_key, status) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'queued')",
        row,
    )?;
    Ok(())
}

/// Count `gas` of request `id` in each of `key`'s `dimension` windows `now` falls in,
/// unless one has no room for it: `WindowFull` until that window ends.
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

/// Take the gas [`count`] counted for `id` back out of its windows.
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

/// Apply `new` less `old` to `node`'s debt and repay counts: its debt before and
/// after.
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

/// Apply `new` less `old` to the ledger's spent and repaid, and an identity's debt
/// moving from `was` to `now` to its total.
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

/// `value` with `old`'s rise and fall taken back and `new`'s applied.
fn rebook(
    value: U256,
    (old_up, old_down): (U256, U256),
    (up, down): (U256, U256),
) -> U256 {
    let value = value.saturating_add(old_down).saturating_add(up);
    value.saturating_sub(old_up.saturating_add(down))
}

/// Hold `client`'s IP, as `id`'s hold, until `loss_hold` past its first unpaid charge.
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

/// Release `id`'s hold of its client's IP; its `held_until` stays for a rebook.
fn unhold_client(db: &Connection, id: B256) -> rusqlite::Result<()> {
    db.execute("DELETE FROM ip_holds WHERE id = ?1", [&id[..]])?;
    Ok(())
}

/// Store `charge` in `id`'s [`CHARGE`] columns, all NULL for none.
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

/// The rows by status, an included one whose batch reverted as `reverted`; and the
/// [`UNCHARGED`] rows.
pub(crate) fn counts(db: &Connection) -> Result<(BTreeMap<String, u64>, u64), Error> {
    let sql = "SELECT CASE WHEN reverted THEN 'reverted' ELSE status END, count(*) \
               FROM identities GROUP BY 1";
    let statuses = rows(db, sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let sql = format!("SELECT count(*) FROM identities WHERE {UNCHARGED}");
    let pending = db.query_row(&sql, [], first)?;
    Ok((statuses.into_iter().collect(), pending))
}

/// A failure as stored: its name and its fields, a node error's text redacted.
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

/// The failure [`encode_failure`] stored: what a send refuses.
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

/// The columns [`refund`] reads.
const REFUND: &str = "net, l1, owed, surcharge";

/// The refund in the [`REFUND`] columns from `i`.
fn refund(row: &Row, i: usize) -> rusqlite::Result<Refund> {
    let net = u256(row, i)?;
    let (owed, surcharge) = (u256(row, i + 2)?, u256(row, i + 3)?);
    Ok(Refund {
        net,
        for_send: net.saturating_sub(owed).saturating_sub(surcharge),
        l1_bound: u256(row, i + 1)?,
    })
}

/// The columns [`booked`] reads: a row's charge, all NULL until it is booked.
const CHARGE: &str = "spent, refunded, loss, unpaid, unattributed";

/// The charge booked in the [`CHARGE`] columns from `i`.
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

/// The hashes stored end to end in column `i`, none when it is NULL.
fn hashes(row: &Row, i: usize) -> rusqlite::Result<Vec<B256>> {
    let stored = row.get::<_, Option<Vec<u8>>>(i)?.unwrap_or_default();
    Ok(stored.chunks(32).map(B256::from_slice).collect())
}

pub(crate) fn u256(row: &Row, i: usize) -> rusqlite::Result<U256> {
    Ok(U256::from_be_slice(&row.get::<_, Vec<u8>>(i)?))
}

/// `value` as a stored 32-byte word.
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
