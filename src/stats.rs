//! What the ledger holds now: rows by status, the losses not yet charged, the
//! identities' debt, and what the relayer spent and was repaid. A charged row is
//! dropped `receipt_lag_blocks` after its receipt, so there is no history to sum.

use std::{
    collections::BTreeMap,
    fmt,
    path::Path,
};

use alloy::primitives::U256;
use rusqlite::{
    Connection,
    OpenFlags,
};
use serde_json::{
    json,
    Value,
};

use crate::{
    ledger::{
        counts,
        debt,
        ledger,
        versioned,
    },
    Error,
};

/// The ledger's numbers.
#[derive(Debug, Default)]
pub struct Stats {
    /// Rows by status; an included one whose batch reverted counts as `reverted`.
    pub requests: BTreeMap<String, u64>,
    /// Landed rows whose loss is not yet charged.
    pub pending: u64,
    /// The identities' losses not yet repaid, in wei.
    pub debt: U256,
    /// What the relayer's sends cost, with the value of each skipped refund, in wei.
    pub spent: U256,
    /// What their refunds repaid, in wei: while under `spent`, quotes carry a
    /// surcharge.
    pub repaid: U256,
}

impl Stats {
    /// The numbers as JSON, wei amounts as decimal strings.
    pub fn json(&self) -> Value {
        json!({
            "requests": self.requests,
            "pending": self.pending,
            "debt": self.debt.to_string(),
            "spent": self.spent.to_string(),
            "repaid": self.repaid.to_string(),
        })
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let requests = self.requests.iter().map(|(s, n)| format!("{s} {n}"));
        let requests = requests.collect::<Vec<_>>().join(", ");
        let requests = if requests.is_empty() {
            "none"
        } else {
            &requests
        };
        writeln!(f, "requests      {requests}")?;
        writeln!(f, "pending       {}", self.pending)?;
        writeln!(f, "debt          {} wei", self.debt)?;
        writeln!(f, "spent         {} wei", self.spent)?;
        writeln!(f, "repaid        {} wei", self.repaid)
    }
}

/// The numbers of the ledger at `db`, opened read-only and of the schema version a
/// relayer runs.
pub fn stats(db: &Path) -> Result<Stats, Error> {
    let path = db;
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    versioned(&db, path)?;
    let (requests, pending) = counts(&db)?;
    let (spent, repaid) = ledger(&db)?;
    Ok(Stats {
        requests,
        pending,
        debt: debt(&db)?,
        spent,
        repaid,
    })
}
