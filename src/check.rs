//! The relayer's own preconditions on a request, checked before it sends:
//! canonical data, the refund, the target, what kind of batch it is, the deadline
//! and the gas limit.

use std::{
    collections::BTreeSet,
    fmt::Display,
};

use alloy::{
    eips::BlockId,
    network::TransactionBuilder,
    primitives::{
        Address,
        Bytes,
        B256,
        U256,
    },
    providers::Provider,
    rpc::{
        json_rpc::ErrorPayload,
        types::{
            simulate::SimCallResult,
            BlockOverrides,
            TransactionRequest,
        },
    },
    sol_types::{
        SolCall,
        SolError,
        SolValue,
    },
    transports::TransportError,
};
use libid_contracts::{
    bindings::wallet::{
        decode_executions,
        encode_executions,
        ExecuteAuthorization,
        ExecuteMessage,
        Execution,
        IWebWallet,
        WalletFactory,
        AUTHORIZED_MODE,
    },
    wallet_target::{
        check_target,
        Target,
    },
    WalletRegistryError,
};
use serde::Deserialize;

use crate::{
    config::Config,
    gas,
};

/// The create path's wallet: `WalletFactory.createAndExecute(platformId, idNode, salt, …)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Create {
    /// The genesis identity's platform.
    pub platform_id: B256,
    /// The genesis identity's id node.
    pub id_node: B256,
    /// The wallet's salt.
    pub salt: U256,
}

/// The block times a deadline may run past `validUntil` plus the inclusion window: a
/// relay read at a node behind the quote's.
const DEADLINE_SLACK: u32 = 2;

/// A wallet's genesis identity, `(platformId, idNode)`: what a loss is charged to.
pub type Identity = (B256, B256);

/// What the relayer sends, its refund repaying the gas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A batch that signs its wallet in, with room for this many [`logins`], one more
    /// when it creates the wallet.
    SignIn(u64),
    /// A batch of an existing wallet signed only by sessions live at its `at`, with room
    /// for this many [`logins`].
    Session(u64),
    /// A session batch of refund calls only.
    Repay,
}

impl Kind {
    /// Whether the batch may repay its identity's debt: a repay batch or a sign-in.
    pub(crate) fn repays(self) -> bool {
        !matches!(self, Self::Session(_))
    }

    /// Whether its gas counts in its identity's windows: not with a login, whose fresh
    /// proof bounds it.
    pub(crate) fn windowed(self) -> bool {
        matches!(self, Self::Session(0) | Self::Repay)
    }

    /// The highest gas limit of its kind.
    pub(crate) fn max_gas(self, config: &Config) -> u64 {
        match self {
            Self::SignIn(logins) | Self::Session(logins) => config
                .login_gas
                .saturating_mul(logins)
                .saturating_add(config.session_gas_limit)
                .min(config.max_gas_limit),
            Self::Repay => config.repay_gas_limit,
        }
    }
}

/// What the relayer asks of an identity beside the gas: its debt, and a surcharge
/// while the ledger's losses exceed its repayments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Terms {
    /// The identity's losses not yet repaid.
    pub debt: U256,
    /// A repay batch of the identity failed: no batch of it is taken again.
    pub repay_failed: bool,
    /// The ledger's spent is above its repaid.
    pub surcharging: bool,
}

impl Terms {
    /// The surcharge on `price`: `fee_percent` of it while surcharging, else 0.
    pub(crate) fn surcharge(&self, price: U256, config: &Config) -> U256 {
        match self.surcharging {
            true => price * U256::from(config.fee_percent) / U256::from(100),
            false => U256::ZERO,
        }
    }

    /// `RepayFailed` for an identity whose repay failed; `DebtOwed` for one with a
    /// debt, unless `kind` may repay it.
    #[allow(clippy::result_large_err)] // the `Refusal` that its callers return
    pub(crate) fn admit(&self, kind: Kind) -> Result<(), Refusal> {
        if self.repay_failed {
            return Err(Refusal::RepayFailed);
        }
        if !self.debt.is_zero() && !kind.repays() {
            return Err(Refusal::DebtOwed { debt: self.debt });
        }
        Ok(())
    }
}

/// A signed batch to relay. Its `value` is the one `data` carries.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// The wallet that runs the batch.
    pub wallet: Address,
    /// Set when the wallet is created in the same transaction.
    #[serde(default)]
    pub create: Option<Create>,
    /// `execute(AUTHORIZED_MODE, data)`'s `data`, signed.
    pub data: Bytes,
    /// The gas limit the client's refund was priced for; the send's limit is at most this.
    pub gas_limit: u64,
}

/// A request that passed every check: the only thing the relayer queues.
#[derive(Clone, Debug)]
pub struct Checked {
    /// The wallet that runs the batch.
    pub(crate) wallet: Address,
    /// The batch's deadline.
    pub(crate) deadline: u64,
    /// The transaction to send, at the cap from R; simulated at its cap bounded by M.
    pub(crate) tx: TransactionRequest,
    /// `R - value`: the most a send may cost the relayer.
    pub(crate) net: U256,
    /// The L1 fee bound with its margin, which the refund covers.
    pub(crate) l1_fee_bound: U256,
    /// The wallet's genesis identity.
    pub(crate) identity: Identity,
    /// What the relayer sends.
    pub(crate) kind: Kind,
    /// The identity's debt the refund repays.
    pub(crate) owed: U256,
    /// The surcharge the refund pays.
    pub(crate) surcharge: U256,
    /// What the refund keeps for the [`second_step`], 0 without one.
    pub(crate) reserved: U256,
}

/// Why a request is not sent.
#[derive(Debug)]
pub enum Refusal {
    /// `data` does not decode, or does not re-encode to itself byte for byte.
    NoncanonicalData,
    /// No top-level `Execution(relayer, R, "")` in the batch.
    RefundMissing,
    /// The batch carries no sign-in, a top-level `addSessionByLogin` of the wallet or
    /// its `linkIdentity` while it never had a session, and is not a batch of an
    /// existing wallet signed only by sessions live at its `at`, at most
    /// [`SESSIONS`] of them.
    SignInMissing,
    /// The wallet never had a session, and the relayer opens no new ones on this chain.
    OnboardingClosed,
    /// `R - value` does not cover the gas and L1 fee bound, with the identity's debt
    /// and the surcharge.
    RefundTooLow {
        /// The batch's refund.
        refund: U256,
        /// The least refund the relayer accepts.
        required: U256,
    },
    /// The signed batch needs a higher gas limit than the one its refund was priced for.
    GasLimitTooLow {
        /// The limit to price a re-signed batch for: the zero bytes its client fills
        /// priced as nonzero.
        required: u64,
    },
    /// The gas limit is above the configured `max_gas_limit`.
    GasLimitTooHigh {
        /// The highest gas limit relayed.
        max: u64,
    },
    /// The signed transaction would be over the bytes a node's pool accepts.
    TooLarge {
        /// The most bytes of a signed transaction.
        max: u64,
    },
    /// The batch's value is above the configured `max_value`.
    ValueTooHigh {
        /// The most value relayed, in wei.
        max: U256,
    },
    /// The contracts do not vouch for the target as a factory wallet.
    UnknownWallet,
    /// The target runs a release outside the configured supported set.
    UnsupportedRelease {
        /// The target's release version.
        version: u64,
    },
    /// The batch's deadline falls before the inclusion window ends.
    Expired,
    /// The batch's deadline is past the latest a quote signed now and `queue_wait`
    /// give.
    DeadlineTooFar {
        /// The latest deadline relayed, in unix seconds.
        max: u64,
    },
    /// The simulation reverted, decoded on the wallet route where it can be.
    Reverted {
        /// The decoded error.
        error: Option<WalletRegistryError>,
        /// The revert data.
        data: Bytes,
    },
    /// The relayer's balance at its send does not cover its worst cost and value.
    RelayerUnderfunded {
        /// The balance at the pinned block.
        balance: U256,
        /// The send's worst cost plus its value.
        required: U256,
    },
    /// Another batch of the wallet's genesis identity is in flight.
    IdentityBusy {
        /// The request in flight.
        id: B256,
    },
    /// The identity owes losses, and the batch is not one that repays them: a repay
    /// batch or a sign-in.
    DebtOwed {
        /// The identity's debt, in wei.
        debt: U256,
    },
    /// A repay batch of the identity failed: no batch of it is taken again.
    RepayFailed,
    /// A window of the identity's or the client's gas is full.
    WindowFull {
        /// When the window ends, in unix seconds.
        until: u64,
    },
    /// A batch from the client's IP did not repay, and the identity never repaid one.
    ClientHeld {
        /// When the hold ends, in unix seconds.
        until: u64,
    },
    /// Sending paused, for any reason `Relayer::paused` names.
    Paused,
    /// The node could not answer.
    Node(String),
}

impl Refusal {
    /// The refusal's name, as the API and metrics report it.
    pub fn name(&self) -> &'static str {
        match self {
            Self::NoncanonicalData => "NoncanonicalData",
            Self::RefundMissing => "RefundMissing",
            Self::SignInMissing => "SignInMissing",
            Self::OnboardingClosed => "OnboardingClosed",
            Self::RefundTooLow { .. } => "RefundTooLow",
            Self::GasLimitTooLow { .. } => "GasLimitTooLow",
            Self::GasLimitTooHigh { .. } => "GasLimitTooHigh",
            Self::TooLarge { .. } => "TooLarge",
            Self::ValueTooHigh { .. } => "ValueTooHigh",
            Self::UnknownWallet => "UnknownWallet",
            Self::UnsupportedRelease { .. } => "UnsupportedRelease",
            Self::Expired => "Expired",
            Self::DeadlineTooFar { .. } => "DeadlineTooFar",
            Self::Reverted { .. } => "Reverted",
            Self::RelayerUnderfunded { .. } => "RelayerUnderfunded",
            Self::IdentityBusy { .. } => "IdentityBusy",
            Self::DebtOwed { .. } => "DebtOwed",
            Self::RepayFailed => "RepayFailed",
            Self::WindowFull { .. } => "WindowFull",
            Self::ClientHeld { .. } => "ClientHeld",
            Self::Paused => "Paused",
            Self::Node(_) => "Node",
        }
    }
}

impl Request {
    /// Check this request against `config` on the chain `provider` reads, and its
    /// identity's `terms`, and set its gas limit from its simulation.
    pub async fn check_with<P: Provider>(
        &self,
        provider: &P,
        config: &Config,
        terms: impl FnOnce(Identity) -> Result<Terms, String>,
    ) -> Result<Checked, Refusal> {
        under_max(self.gas_limit, config.max_gas_limit)?;
        let (message, authorization, executions) =
            decode(&self.data).ok_or(Refusal::NoncanonicalData)?;
        under_max_value(message.value, config)?;
        let (wallet, create, value) = (self.wallet, self.create, message.value);
        let unchecked = outer(config, wallet, create, &self.data, value);
        gas::under_max_size(config, &unchecked)?;
        let refund = refund(&executions, config.relayer).ok_or(Refusal::RefundMissing)?;
        let call = target(provider, config, wallet, create, &self.data, value);
        let identity = genesis(provider, wallet, create);
        let parts = (&message, &authorization, &executions[..]);
        let kind = kind(provider, config, wallet, parts);
        let second = second_step(provider, config, wallet, &executions);
        // The target refuses before the kind.
        let target = async {
            let (call, identity, kind, second) =
                tokio::join!(call, identity, kind, second);
            let call = call?;
            Ok((call, kind?, identity?, second?))
        };
        // Only the target and the kind refuse for the request; the rest fail as the node.
        let (header, (call, kind, identity, second), tip, l1_fee_bound) = tokio::try_join!(
            gas::latest(provider),
            target,
            gas::tip(provider, config.tip_percentile),
            gas::l1_fee_bound(
                provider,
                config,
                &unchecked,
                self.gas_limit,
                BlockId::latest()
            ),
        )?;
        let (window, deadline) = (config.inclusion_window, message.deadline.to());
        let late = covered(deadline, header.timestamp.saturating_add(window.as_secs()))?;
        let slack = DEADLINE_SLACK * config.block_time;
        let wait = config.quote_validity + config.queue_wait + slack;
        let max = late + wait.as_secs_f64().ceil() as u64;
        if deadline > max {
            return Err(Refusal::DeadlineTooFar { max });
        }
        under_max(self.gas_limit, kind.max_gas(config))?;
        let terms = terms(identity).map_err(Refusal::Node)?;
        terms.admit(kind)?;
        let head = gas::Head::of(config, &header)?;
        let (root_gas, root_l1) = second;
        let (gas, l1) = (self.gas_limit + root_gas, l1_fee_bound + root_l1);
        let cost = gas::cost(gas, head.floor, l1);
        let (owed, surcharge) = (terms.debt, terms.surcharge(cost, config));
        let due = cost.saturating_add(owed).saturating_add(surcharge);
        let Some(net) = refund.checked_sub(value).filter(|net| *net >= due) else {
            let required = value.saturating_add(due);
            return Err(Refusal::RefundTooLow { refund, required });
        };
        let floors = floors(&message);
        let parts = (&message, &authorization);
        let (sim, cuts) = tokio::join!(
            gas::simulate(provider, &call, late),
            cuts(provider, config, (wallet, create), parts, &executions, late),
        );
        let before = cuts?.map(|cuts| before(&cuts, &executions));
        let (create, priced_for) = (create.is_some(), self.gas_limit);
        let refunds = refunds(&executions, config.relayer);
        let fillable = gas::fillable(&message, &authorization, refunds);
        let limit = relay_limit(
            sim?,
            (&floors, before.as_deref()),
            create,
            priced_for,
            fillable,
        )?;
        // The fee cap the rest of the refund pays for at the limits sent: at least the
        // floor.
        let cap = (net - owed - surcharge - l1) / U256::from(limit + root_gas);
        let reserved = cap * U256::from(root_gas) + root_l1;
        let cap = u128::try_from(cap).unwrap_or(u128::MAX);
        let at_cap = |cap: u128| {
            call.clone()
                .with_gas_limit(limit)
                .with_max_fee_per_gas(cap)
                .with_max_priority_fee_per_gas(tip.min(cap))
                .with_chain_id(config.chain_id)
        };
        // Run at the cap a send uses; queued at the cap from R.
        let sent = cap.min(head.fee_bound(config));
        simulate(provider, &at_cap(sent), None, late).await?;
        let tx = at_cap(cap);
        Ok(Checked {
            wallet,
            deadline,
            tx,
            net,
            l1_fee_bound,
            identity,
            kind,
            owed,
            surcharge,
            reserved,
        })
    }
}

/// The message `data` carries, its authorization and its batch, all canonical.
pub(crate) fn decode(
    data: &Bytes,
) -> Option<(ExecuteMessage, ExecuteAuthorization, Vec<Execution>)> {
    let (message, authorization) = ExecuteMessage::from_authorized_data(data).ok()?;
    let executions = decode_executions(&message.execution_calldata).ok()?;
    Some((message, authorization, executions))
}

/// R: what the batch's top-level `Execution(relayer, R, "")` calls pay.
fn refund(executions: &[Execution], relayer: Address) -> Option<U256> {
    refunds(executions, relayer).reduce(U256::saturating_add)
}

/// What the relayer sends: a batch that signs its wallet in, unless the wallet never had a
/// session where onboarding is closed; else a batch of an existing wallet whose every
/// signature is by a session live at its `at`, a repay batch when its calls are all
/// refunds; else `SignInMissing`. A sign-in creates a wallet with no code: [`target`]
/// refuses one without `create`.
pub(crate) async fn kind<P: Provider>(
    provider: &P,
    config: &Config,
    wallet: Address,
    (message, authorization, executions): (
        &ExecuteMessage,
        &ExecuteAuthorization,
        &[Execution],
    ),
) -> Result<Kind, Refusal> {
    let new = provider.get_code_at(wallet).await.map_err(node)?.is_empty();
    let logins = logins(provider, config, (wallet, new), executions).await?;
    match signed_in(provider, wallet, new, executions).await {
        Ok(()) => {
            let open = config.relay_onboarding;
            match open || had_session(provider, wallet, new).await? {
                true => Ok(Kind::SignIn(logins + u64::from(new))),
                false => Err(Refusal::OnboardingClosed),
            }
        }
        Err(Refusal::SignInMissing) if !new => {
            let at = message.at.to::<u64>();
            if !live(provider, wallet, authorization, at).await? {
                return Err(Refusal::SignInMissing);
            }
            let repays = refunds(executions, config.relayer).count() == executions.len();
            Ok(match repays && !executions.is_empty() {
                true => Kind::Repay,
                false => Kind::Session(logins),
            })
        }
        Err(e) => Err(e),
    }
}

/// The most sessions a session batch is signed by.
pub const SESSIONS: usize = 16;

/// Every one of `authorization`'s signatures, at least one, is by a session of `wallet`
/// live now and active before `at`, of at most [`SESSIONS`]; each read once.
async fn live<P: Provider>(
    provider: &P,
    wallet: Address,
    authorization: &ExecuteAuthorization,
    at: u64,
) -> Result<bool, Refusal> {
    let wallet = IWebWallet::new(wallet, provider);
    let keys: BTreeSet<&Bytes> =
        authorization.signatures.iter().map(|s| &s.key).collect();
    if keys.is_empty() || keys.len() > SESSIONS {
        return Ok(false);
    }
    for key in keys {
        let session = wallet.sessionOf(key.clone()).call().await.map_err(node)?;
        if session.identity == B256::ZERO || session.activeAt.to::<u64>() >= at {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The wallet functions that take a login.
const LOGIN_CALLS: [[u8; 4]; 3] = [
    IWebWallet::addSessionByLoginCall::SELECTOR,
    IWebWallet::linkIdentityCall::SELECTOR,
    IWebWallet::removeSessionsByLoginCall::SELECTOR,
];

/// How many of the batch's logins have room: its top-level calls of a login function, on
/// its own wallet or another of the factory's, up to its wallet's threshold on chain, 1
/// for a `new` one, and one more, a link or a removal beside a sign-in. Each takes a
/// fresh proof, which the wallet registry spends.
async fn logins<P: Provider>(
    provider: &P,
    config: &Config,
    (wallet, new): (Address, bool),
    executions: &[Execution],
) -> Result<u64, Refusal> {
    let takes = |e: &&Execution| LOGIN_CALLS.iter().any(|s| e.callData.starts_with(s));
    let mut calls = executions.iter().filter(takes).peekable();
    if calls.peek().is_none() {
        return Ok(0);
    }
    let threshold = match new {
        true => 1,
        false => {
            let wallet = IWebWallet::new(wallet, provider);
            wallet.threshold().call().await.map_err(node)?
        }
    };
    let mut logins = 0;
    for e in calls.take(usize::from(threshold) + 1) {
        let counts = calls_own(e, wallet) || {
            let target = check_target(provider, config.factory, e.target);
            matches!(target.await.map_err(node)?, Some(Target::FactoryWallet(_)))
        };
        logins += u64::from(counts);
    }
    Ok(logins)
}

/// Whether `e`, a top-level call of `wallet`'s batch, calls `wallet` itself.
fn calls_own(e: &Execution, wallet: Address) -> bool {
    e.target == wallet || e.target == Address::ZERO
}

/// The gas limit of a second step. A root operation needs up to 132k, the revoke of a
/// passkey that is the last admin session; one that needs more than this limit does not
/// run at it, so it is not sent.
const ROOT_GAS: u64 = 150_000;

/// The second step of a batch: `wallet`'s `executeRoot(id)`.
pub(crate) fn execute_root(wallet: Address, id: B256) -> TransactionRequest {
    let execute = IWebWallet::executeRootCall::new((id,)).abi_encode();
    let tx = TransactionRequest::default().to(wallet);
    tx.input(execute.into()).gas_limit(ROOT_GAS)
}

/// The gas limit and L1 fee bound of the second step that the batch's refund pays for: of
/// the one root operation that it queues in its own wallet, when the wallet's root delay
/// is at most `max_root_delay`. Zeros without one.
pub(crate) async fn second_step<P: Provider>(
    provider: &P,
    config: &Config,
    wallet: Address,
    executions: &[Execution],
) -> Result<(u64, U256), Refusal> {
    let queue = IWebWallet::queueRootCall::SELECTOR;
    let queues = |e: &&Execution| calls_own(e, wallet) && e.callData.starts_with(&queue);
    if executions.iter().filter(queues).count() != 1 {
        return Ok((0, U256::ZERO));
    }
    // A wallet with no code gets no delay from its creation.
    let code = provider.get_code_at(wallet).await.map_err(node)?;
    if !code.is_empty() {
        let delay = IWebWallet::new(wallet, provider).rootDelay().call().await;
        if u64::from(delay.map_err(node)?) > config.max_root_delay.as_secs() {
            return Ok((0, U256::ZERO));
        }
    }
    let (tx, at) = (execute_root(wallet, B256::ZERO), BlockId::latest());
    let l1 = gas::l1_fee_bound(provider, config, &tx, ROOT_GAS, at).await?;
    Ok((ROOT_GAS, l1))
}

/// `SignInMissing` unless the batch signs its wallet in: a top-level call of the wallet,
/// itself or `address(0)`, to `addSessionByLogin`, or to `linkIdentity` while the
/// wallet is `new`, with no code, or never had a session. A login runs only on a fresh
/// proof.
async fn signed_in<P: Provider>(
    provider: &P,
    wallet: Address,
    new: bool,
    executions: &[Execution],
) -> Result<(), Refusal> {
    let own = executions
        .iter()
        .filter(|e| calls_own(e, wallet))
        .filter_map(|e| e.callData.get(..4));
    let selectors: Vec<&[u8]> = own.collect();
    let calls = |selector: [u8; 4]| selectors.contains(&&selector[..]);
    if calls(IWebWallet::addSessionByLoginCall::SELECTOR) {
        return Ok(());
    }
    if !calls(IWebWallet::linkIdentityCall::SELECTOR) {
        return Err(Refusal::SignInMissing);
    }
    match had_session(provider, wallet, new).await? {
        false => Ok(()),
        true => Err(Refusal::SignInMissing),
    }
}

/// Whether `wallet` ever had a session: never while it is `new`, with no code.
async fn had_session<P: Provider>(
    provider: &P,
    wallet: Address,
    new: bool,
) -> Result<bool, Refusal> {
    if new {
        return Ok(false);
    }
    let wallet = IWebWallet::new(wallet, provider);
    wallet.hadSession().call().await.map_err(node)
}

/// The values of the batch's top-level `Execution(relayer, R, "")` calls.
pub(crate) fn refunds(
    executions: &[Execution],
    relayer: Address,
) -> impl Iterator<Item = U256> + Clone + '_ {
    executions
        .iter()
        .filter(move |e| e.target == relayer && e.callData.is_empty())
        .map(|e| e.value)
}

/// The gas limit of the run `sim`, for its signed `floors` with the gas `before` each
/// call, and its path; at most the limit its refund was priced for. A refusal reports
/// the limit with the `fillable` gas a re-signed batch may add.
#[allow(clippy::result_large_err)] // the `Refusal` that its callers return
fn relay_limit(
    sim: SimCallResult,
    (floors, before): (&[u64], Option<&[u64]>),
    create: bool,
    priced_for: u64,
    fillable: u64,
) -> Result<u64, Refusal> {
    if !sim.status {
        return Err(reverted(sim.return_data));
    }
    let required = gas::limit(&sim, 0, floors, before, create);
    if required > priced_for {
        let required = gas::limit(&sim, fillable, floors, before, create);
        return Err(Refusal::GasLimitTooLow { required });
    }
    Ok(required)
}

/// The most calls a batch may have for its cuts to be run: two over a client's longest
/// sign-in at a threshold of 4, its logins, a session, a bind, four claims, an approval,
/// a swap and the refund.
const PREFIXES: usize = 15;

/// The most cuts one request runs. A node runs them on one block's gas and its own cap,
/// 50M by default on reth: four of the longest sign-in, with a link, use at most 32M.
const CUTS: usize = 4;

/// A cut of a batch: the gas it used, and its EIP-7623 calldata floor.
pub(crate) type Cut = (u64, u64);

/// Each cut of `message`'s batch, its first `k` calls with their floors for `k` from 0
/// to all, run [`CUTS`] a request, in a block at `time`, to its signatures, which sign
/// only the whole batch. `None` with over [`PREFIXES`] calls, or a cut that does not run
/// to them; a node error as `Node`.
pub(crate) async fn cuts<P: Provider>(
    provider: &P,
    config: &Config,
    (wallet, create): (Address, Option<Create>),
    (message, authorization): (&ExecuteMessage, &ExecuteAuthorization),
    executions: &[Execution],
    time: u64,
) -> Result<Option<Vec<Cut>>, Refusal> {
    if executions.len() > PREFIXES {
        return Ok(None);
    }
    let cut = |k: usize| {
        let message = ExecuteMessage {
            execution_calldata: encode_executions(&executions[..k]),
            call_gas: message.call_gas.get(..k)?.to_vec(),
            ..message.clone()
        };
        let data = message.authorized_data(authorization.clone());
        Some(outer(config, wallet, create, &data, message.value))
    };
    let cuts: Option<Vec<_>> = (0..=executions.len()).map(cut).collect();
    let Some(cuts) = cuts else {
        return Ok(None);
    };
    let input = |c: &TransactionRequest| c.input().map(|i| gas::floor(i));
    let floors: Vec<_> = cuts.iter().map(|c| input(c).unwrap_or_default()).collect();
    let mut runs = vec![];
    for cuts in cuts.chunks(CUTS) {
        runs.extend(gas::simulate_all(provider, cuts.to_vec(), time).await?);
    }
    let unsigned = IWebWallet::ExecutionNotSigned::SELECTOR;
    let ran = |r: &SimCallResult| r.status || r.return_data[..] == unsigned;
    if runs.len() != executions.len() + 1 || !runs.iter().all(ran) {
        return Ok(None);
    }
    Ok(Some(runs.iter().map(|r| r.gas_used).zip(floors).collect()))
}

/// The gas used before each call of the batch: its cut before it, with the calldata
/// gas of the calls the cut leaves out.
pub(crate) fn before(cuts: &[Cut], executions: &[Execution]) -> Vec<u64> {
    let calldata: Vec<_> = executions
        .iter()
        .map(|e| gas::calldata_gas(&e.abi_encode()))
        .collect();
    let left_out = |i: usize| calldata[i..].iter().sum::<u64>();
    (0..executions.len())
        .map(|i| cuts[i].0 + left_out(i))
        .collect()
}

/// `message`'s signed floors, one per call.
pub(crate) fn floors(message: &ExecuteMessage) -> Vec<u64> {
    let floor = |g: &U256| u64::try_from(*g).unwrap_or(u64::MAX);
    message.call_gas.iter().map(floor).collect()
}

/// `GasLimitTooHigh` above `max`.
#[allow(clippy::result_large_err)] // the `Refusal` that its callers return
pub(crate) fn under_max(gas_limit: u64, max: u64) -> Result<(), Refusal> {
    (gas_limit <= max)
        .then_some(())
        .ok_or(Refusal::GasLimitTooHigh { max })
}

/// `ValueTooHigh` above `config.max_value`.
#[allow(clippy::result_large_err)] // the `Refusal` that its callers return
pub(crate) fn under_max_value(value: U256, config: &Config) -> Result<(), Refusal> {
    match config.max_value {
        Some(max) if value > max => Err(Refusal::ValueTooHigh { max }),
        _ => Ok(()),
    }
}

/// `late`, unless `deadline` falls before it.
#[allow(clippy::result_large_err)] // the `Refusal` that its callers return
fn covered(deadline: u64, late: u64) -> Result<u64, Refusal> {
    if deadline < late {
        return Err(Refusal::Expired);
    }
    Ok(late)
}

/// The relayer's call of `wallet`'s batch `data` with `value`, when the contracts
/// vouch for the wallet on a supported release.
pub(crate) async fn target<P: Provider>(
    provider: &P,
    config: &Config,
    wallet: Address,
    create: Option<Create>,
    data: &Bytes,
    value: U256,
) -> Result<TransactionRequest, Refusal> {
    let created = async {
        let Some(c) = create else {
            return Ok(());
        };
        let factory = WalletFactory::new(config.factory, provider);
        let address = factory.walletAddress(c.platform_id, c.id_node, c.salt);
        match address.call().await.map_err(node)? == wallet {
            true => Ok(()),
            false => Err(Refusal::UnknownWallet),
        }
    };
    let vouched = vouched(provider, config, wallet, create.is_some());
    tokio::try_join!(created, vouched)?;
    Ok(outer(config, wallet, create, data, value))
}

/// The genesis identity of a wallet [`target`] vouched for: `create`'s, or read from
/// the wallet.
pub(crate) async fn genesis<P: Provider>(
    provider: &P,
    wallet: Address,
    create: Option<Create>,
) -> Result<Identity, Refusal> {
    if let Some(c) = create {
        return Ok((c.platform_id, c.id_node));
    }
    let wallet = IWebWallet::new(wallet, provider);
    let genesis = wallet.genesisIdentity().call().await.map_err(node)?;
    Ok((genesis.platformId, genesis.idNode))
}

/// The relayer's call of `wallet`'s batch `data` with `value`, unchecked.
pub(crate) fn outer(
    config: &Config,
    wallet: Address,
    create: Option<Create>,
    data: &Bytes,
    value: U256,
) -> TransactionRequest {
    let call = TransactionRequest::default()
        .with_from(config.relayer)
        .with_value(value);
    let data = data.clone();
    if let Some(c) = create {
        let input = (c.platform_id, c.id_node, c.salt, AUTHORIZED_MODE, data);
        let input = WalletFactory::createAndExecuteCall::new(input).abi_encode();
        return call.with_to(config.factory).with_input(input);
    }
    let input = IWebWallet::executeCall::new((AUTHORIZED_MODE, data)).abi_encode();
    call.with_to(wallet).with_input(input)
}

/// The contracts vouch for `wallet` as a factory wallet on a supported release: on the
/// create path with no code yet, the factory's latest. An EIP-7702 account is not one.
pub(crate) async fn vouched<P: Provider>(
    provider: &P,
    config: &Config,
    wallet: Address,
    create: bool,
) -> Result<(), Refusal> {
    let new = create && provider.get_code_at(wallet).await.map_err(node)?.is_empty();
    let version = if new {
        let factory = WalletFactory::new(config.factory, provider);
        factory.latest().call().await.map_err(node)?.version
    } else {
        let vouched = check_target(provider, config.factory, wallet);
        match vouched.await.map_err(node)? {
            Some(Target::FactoryWallet(release)) => release.version,
            _ => return Err(Refusal::UnknownWallet),
        }
    };
    if !config.supported_releases.contains(&version) {
        return Err(Refusal::UnsupportedRelease { version });
    }
    Ok(())
}

/// `tx`, as it is sent, still runs after the block `at` and at `late`, which
/// `deadline` is not before.
pub(crate) async fn rerun<P: Provider>(
    provider: &P,
    tx: &TransactionRequest,
    deadline: u64,
    at: BlockId,
    late: u64,
) -> Result<(), Refusal> {
    let late = covered(deadline, late)?;
    simulate(provider, tx, Some(at), late).await
}

/// `tx` runs without reverting after `block`, latest by default, and with its
/// timestamp at `late`.
async fn simulate<P: Provider>(
    provider: &P,
    tx: &TransactionRequest,
    block: Option<BlockId>,
    late: u64,
) -> Result<(), Refusal> {
    let at_late = BlockOverrides {
        time: Some(late),
        ..Default::default()
    };
    let call = |overrides| async move {
        let call = provider.call(tx.clone()).block_opt(block);
        call.with_block_overrides_opt(overrides)
            .await
            .map_err(refusal)
    };
    tokio::try_join!(call(None), call(Some(at_late)))?;
    Ok(())
}

/// What a `Node` refusal of a node's error response starts with.
const ANSWERED: &str = "the node answered: ";

/// A node's error response to a call that reverted: code 3, or a message naming a
/// revert, as geth's `execution reverted` with no data.
pub(crate) fn reverts(resp: &ErrorPayload) -> bool {
    resp.code == 3 || resp.message.contains("revert")
}

/// A revert, a node's error response, or another node error.
pub(crate) fn refusal(e: TransportError) -> Refusal {
    match e.as_error_resp() {
        Some(resp) if reverts(resp) => {
            reverted(resp.as_revert_data().unwrap_or_default())
        }
        Some(resp) => {
            Refusal::Node(format!("{ANSWERED}{} ({})", resp.message, resp.code))
        }
        _ => node(e),
    }
}

/// The message of the node's error response a `Node` refusal's text carries, if any.
pub(crate) fn answered(e: &str) -> Option<&str> {
    e.strip_prefix(ANSWERED)
}

/// A revert with `data`, decoded on the wallet route where it can be.
pub(crate) fn reverted(data: Bytes) -> Refusal {
    let error = WalletRegistryError::decode(&data);
    Refusal::Reverted { error, data }
}

pub(crate) fn node(e: impl Display) -> Refusal {
    Refusal::Node(e.to_string())
}

/// A ledger failure, refused as the node's and named the ledger's.
pub(crate) fn ledger_failure(e: impl Display) -> Refusal {
    Refusal::Node(format!("the ledger: {e}"))
}

#[cfg(test)]
mod tests {
    use alloy::rpc::json_rpc::ErrorPayload;
    use libid_contracts::bindings::wallet::IWebWallet::IWebWalletCalls;

    use super::*;

    #[test]
    fn a_revert_with_no_data_answered_as_an_error_is_a_revert() {
        let resp = ErrorPayload {
            code: -32000,
            message: "execution reverted".into(),
            data: None,
        };
        let refused = refusal(TransportError::ErrorResp(resp));
        assert!(matches!(refused, Refusal::Reverted { .. }), "{refused:?}");
    }

    /// A login function takes a platform, a verifier's version and a payload first.
    #[test]
    fn every_login_function_of_the_wallet_is_counted() {
        let types = |s: &str| {
            let types = s.split(['(', ',', ')']).skip(1).take(3);
            types.eq(["bytes32", "uint16", "bytes"])
        };
        let calls = IWebWalletCalls::SELECTORS
            .iter()
            .zip(IWebWalletCalls::SIGNATURES);
        let logins = calls
            .filter(|(_, s)| types(s))
            .map(|(selector, _)| *selector);
        let (mut logins, mut known): (Vec<_>, _) = (logins.collect(), LOGIN_CALLS);
        logins.sort_unstable();
        known.sort_unstable();
        assert_eq!(logins, known, "the contracts' login functions changed");
    }
}
