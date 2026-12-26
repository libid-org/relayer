//! The quote and the relay-time gas limit on anvil, on the create path and existing
//! factory wallets. Needs `anvil` on `PATH`.

#![allow(dead_code, unused_imports)]

include!("common/onboarding.rs");

use alloy::{
    primitives::keccak256,
    sol_types::SolError,
};
use libid_contracts::deploy::deploy_with_ctor;
use relayer::{
    check::Checked,
    config::FeeParams,
    quote::{
        Draft,
        Quote,
    },
};

alloy::sol! { function transfer(address to, uint256 amount) returns (bool); }

/// Records the gas it got in slot 1, calls itself to burn about 160k gas, and
/// records whether that call succeeded in slot 0 instead of reverting.
const SWALLOWER: &str =
    "366019575a60015560006000600160006000305af1600055005b6117705b6001900380601d5700";

/// A linked account: its platform, verifier version and admin session's key.
type Account = (B256, u16, PrivateKeySigner);

impl Onboarding {
    /// `calls` after a login, proof `n`, of a key of `n`s: a batch the relayer takes.
    fn signing_in(&self, n: u8, calls: Vec<Execution>) -> Vec<Execution> {
        let key = Bytes::from([n; 20]);
        [vec![self.login(&key, n)], calls].concat()
    }

    /// A link of identity `n` to the wallet, in a batch of its own.
    fn link(&self, n: u8) -> Execution {
        self.link_of((self.stack.platform, 2 + u16::from(n)), n)
    }

    /// A link of the account that `platform`'s verifier `version` proves, its proof set
    /// apart by `n`.
    fn link_of(&self, (platform, version): (B256, u16), n: u8) -> Execution {
        let wallet = self.wallet;
        let data =
            transaction_data(self.chain_id, wallet, wallet, &Bytes::new(), &admin());
        let list = stub_payload(&StubPayload {
            ceremonyVersion: 1,
            operationDomain: LINK_IDENTITY_DOMAIN,
            authorizationNonce: B256::repeat_byte(n),
            transactionData: data,
        });
        let link = (platform, version, list, admin());
        let link = IWebWallet::linkIdentityCall::new(link);
        call(wallet, self.value, link.abi_encode())
    }

    /// An account of each platform linked, X's the wallet's own, each with an admin
    /// session: its platform, verifier version and that session's key.
    async fn every_platform(&self) -> Vec<Account> {
        use libid_contracts::platform_verifier::PlatformVerifier as P;
        let artifacts = Artifacts::embedded();
        let verifiers =
            CeremonyProofVerifier::new(self.stack.proof_verifier, &self.owner);
        let mut accounts = vec![(self.stack.platform, self.version, self.k.clone())];
        for (n, platform) in [P::GitHub, P::Google, P::Telegram].into_iter().enumerate() {
            let (platform, n) = (platform.platform_id(), 0x61 + n as u8);
            let fee = U256::from(LINK_FEE);
            let stub = deploy_stub_platform_verifier(
                &self.owner,
                &artifacts,
                platform,
                fee,
                None,
            );
            let stub = stub.await.unwrap();
            mined!(verifiers.setVerifier(platform, 2, stub));
            let (id, handle) = (B256::repeat_byte(n), B256::repeat_byte(n + 0x10));
            mined!(StubPlatformVerifier::new(stub, &self.owner).setNodes(id, handle));
            let link = self.link_of((platform, 2), n);
            self.run(link, self.value, vec![&self.k]).await;
            let key = PrivateKeySigner::random();
            let account = keccak256((platform, id).abi_encode());
            let add = (account, key_of(&key), admin());
            let add = IWebWallet::addSessionCall::new(add).abi_encode();
            let add = call(self.wallet, U256::ZERO, add);
            self.run(add, U256::ZERO, vec![&self.k]).await;
            accounts.push((platform, 2, key));
        }
        accounts
    }

    /// `x` alone, signed by `keys` with an ample floor, landed.
    async fn run(&self, x: Execution, value: U256, keys: Vec<&PrivateKeySigner>) {
        let b = Batch(vec![x], value, keys, None);
        let data = self.authorize(&b, Some(&[CALL_GAS])).await;
        let batch = self.outer(&data, value).await;
        let batch = batch.from(self._anvil.addresses()[0]);
        let sent = self.owner.send_transaction(batch).await.unwrap();
        assert!(sent.get_receipt().await.unwrap().status(), "reverted");
        self.owner.evm_mine(None).await.unwrap();
    }

    /// The wallet's threshold raised to `to`, by a root operation of as many of
    /// `accounts` as it takes.
    async fn raise_threshold(&self, accounts: &[Account], to: u8) {
        let now = self.at().threshold().call().await.unwrap();
        if now != to {
            let raise = IWebWallet::setThresholdCall::new((to,)).abi_encode();
            let id = keccak256(&raise);
            let queue = IWebWallet::queueRootCall::new((raise.into(),)).abi_encode();
            let queue = call(self.wallet, U256::ZERO, queue);
            let signers = accounts[..now.into()].iter().map(|(.., key)| key);
            self.run(queue, U256::ZERO, signers.collect()).await;
            mined!(self.at().executeRoot(id));
        }
        assert_eq!(self.at().threshold().call().await.unwrap(), to);
    }

    fn at(&self) -> IWebWallet::IWebWalletInstance<&DynProvider> {
        IWebWallet::new(self.wallet, &self.owner)
    }

    /// A new device's batch: a login of each of the first accounts, adding a key of
    /// `keys` that signs it, then `links` and the refund.
    fn signing_in_with<'a>(
        &self,
        accounts: &[Account],
        keys: &'a [PrivateKeySigner],
        links: Vec<Execution>,
    ) -> Batch<'a> {
        let added: Vec<_> = keys.iter().map(key_of).collect();
        self.logging_in(accounts, &added, keys, links)
    }

    /// [`Self::signing_in_with`], the logins adding `added`.
    fn logging_in<'a>(
        &self,
        accounts: &[Account],
        added: &[Bytes],
        keys: &'a [PrivateKeySigner],
        links: Vec<Execution>,
    ) -> Batch<'a> {
        let logins = accounts.iter().zip(added).zip(0x20..);
        let logins = logins
            .map(|(((p, version, _), key), n)| self.login_of((*p, *version), key, n));
        let mut calls: Vec<_> = logins.chain(links).collect();
        let value = self.value * U256::from(calls.len());
        calls.push(self.repay(value + U256::from(CLAIMED / 100)));
        Batch(calls, value, keys.iter().collect(), None)
    }

    async fn quote_with(&self, config: &Config, b: &Batch<'_>) -> Quote {
        self.try_quote(config, b).await.unwrap()
    }

    async fn try_quote(&self, config: &Config, b: &Batch<'_>) -> Result<Quote, Refusal> {
        let draft = Draft {
            wallet: self.wallet,
            create: self.path().await,
            data: self.authorize(b, None).await,
        };
        draft.quote_with(&self.relayer, config, owing_nothing).await
    }

    /// The logins that `calls` have room for on the wallet's `create` path, quoted and
    /// checked alike: of 1 gas each here, over a session batch's 1.
    async fn room(&self, calls: &[Execution], create: Option<Create>) -> u64 {
        let config = Config {
            session_gas_limit: 1,
            login_gas: 1,
            ..self.config()
        };
        let request = Request {
            create,
            ..self.request_for(calls).await
        };
        let (wallet, data) = (request.wallet, request.data.clone());
        let draft = Draft {
            wallet,
            create,
            data,
        };
        let quoted = draft.quote_with(&self.relayer, &config, owing_nothing);
        let checked = request.check_with(&self.relayer, &config, owing_nothing);
        let refused = (quoted.await.err(), checked.await.err());
        let (
            Some(Refusal::GasLimitTooHigh { max }),
            Some(Refusal::GasLimitTooHigh { max: relayed }),
        ) = refused
        else {
            panic!("{refused:?}")
        };
        assert_eq!(max, relayed);
        max - 1
    }

    /// The relayer's check of `data` at `gas_limit`, without sending.
    async fn check_at(&self, data: &Bytes, gas_limit: u64) -> Result<Checked, Refusal> {
        let request = self.request_at(data, gas_limit).await;
        request
            .check_with(&self.relayer, &self.config(), owing_nothing)
            .await
    }

    /// Onboards, then adds K2, an admin session, and K3 and K4, below quorum, whose
    /// scope is a refund of up to 1 ether and `token.transfer`, each 1 ether a day.
    async fn sessions(&self) -> ([PrivateKeySigner; 3], Address, [B256; 2]) {
        self.land(&self.sign(&self.onboarding()).await, self.value)
            .await;
        let token = Address::repeat_byte(0x70); // returns true to any call
        self.set_code(token, "600160005260206000f3").await;
        let leaf = |to: Address, selector: [u8; 4], max: u128| {
            let leaf = (to, B256::right_padding_from(&selector), U256::from(max));
            keccak256(keccak256(leaf.abi_encode()))
        };
        let refund = leaf(self.relayer_address, [0; 4], CLAIMED);
        let leaves = [refund, leaf(token, transferCall::SELECTOR, 0)];
        let root =
            keccak256((leaves[0].min(leaves[1]), leaves[0].max(leaves[1])).abi_encode());
        let period = U48::from(86_400);
        let allowances = [self.native, token].map(|token| Allowance {
            token,
            amount: CLAIMED,
            period,
        });
        let mut rules = Rules {
            scopeRoot: root,
            allowances: allowances.into(),
            ..Default::default()
        };
        rules.sort_allowances();
        let wallet = IWebWallet::new(self.wallet, &self.owner);
        let session = wallet.sessionOf(key_of(&self.k)).call().await.unwrap();
        let k = [(); 3].map(|_| PrivateKeySigner::random());
        let add = |k: &PrivateKeySigner, policy| {
            let add = (session.identity, key_of(k), policy);
            call(
                self.wallet,
                U256::ZERO,
                IWebWallet::addSessionCall::new(add).abi_encode(),
            )
        };
        let below = Policy {
            rules,
            ..Default::default()
        };
        let adds = vec![
            add(&k[0], admin()),
            add(&k[1], below.clone()),
            add(&k[2], below),
        ];
        let b = Batch(adds, U256::ZERO, vec![&self.k], None);
        let floors = vec![CALL_GAS; b.0.len()];
        self.land(&self.authorize(&b, Some(&floors)).await, U256::ZERO)
            .await;
        // The sessions sign from the second after the block that added them.
        let added = self.now().await;
        self.owner
            .anvil_set_next_block_timestamp(added + 1)
            .await
            .unwrap();
        self.owner.anvil_mine(Some(1), None).await.unwrap();
        assert_eq!(self.now().await, added + 1);
        (k, token, leaves)
    }
}

/// anvil's `eth_simulateV1` reports `gasUsed` and the revert data of a draft.
#[tokio::test]
async fn anvil_simulates_a_draft_to_execution_not_signed() {
    let o = Onboarding::new(true).await;
    let b = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let sim = o.simulated(&o.authorize(&b, None).await, o.value).await;
    assert!(!sim.status && sim.gas_used > 21_000, "{sim:?}");
    // anvil 1.8 returns the revert data only in `error.data`.
    let data = match sim.error.and_then(|e| e.data) {
        Some(data) if sim.return_data.is_empty() => data,
        _ => sim.return_data,
    };
    assert_eq!(data[..], IWebWallet::ExecutionNotSigned::SELECTOR);
}

/// The create path: `callGas` is quoted per call, each under the whole run; a
/// `callGas` signed above the quote is `GasLimitTooLow` with the relay-time limit;
/// the quoted one lands at that limit, and a last call that swallows a failed inner
/// call (`ReferralSplitter._deliver`) gets `callGas` and succeeds.
#[tokio::test]
async fn the_create_path_lands_at_the_relay_time_limit() {
    let o = Onboarding::new(true).await;
    let swallower = Address::repeat_byte(0x5a);
    o.set_code(swallower, SWALLOWER).await;
    let mut calls = o.onboarding();
    calls.push(call(swallower, U256::ZERO, vec![]));
    let b = Batch(calls, o.value, vec![&o.k], None);
    let q = o.quote_with(&o.config(), &b).await;
    // Each floor covers its call, not the whole batch.
    let whole = o.simulated(&o.authorize(&b, None).await, o.value).await;
    let each = q.call_gas.iter().all(|&g| g < whole.gas_used);
    assert!(each, "{:?} of {}", q.call_gas, whole.gas_used);
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let base = latest.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    // At least the base fee grown over the quote's validity and the window, 15 blocks,
    // and at most what a send pays: that, or M × the base fee grown over the validity.
    let grow = |blocks| relayer::config::Eip1559::L1.grow(base.into(), blocks);
    let m = u128::from(o.config().max_fee_percent);
    let floor = grow(15);
    assert!(
        q.max_fee_per_gas >= floor,
        "{} under {floor}",
        q.max_fee_per_gas
    );
    let most = floor.max(grow(10) * m / 100);
    assert!(
        q.max_fee_per_gas <= most,
        "{} over {most}",
        q.max_fee_per_gas
    );

    let twice: Vec<_> = q.call_gas.iter().map(|g| 2 * g).collect();
    let above = o.authorize(&b, Some(&twice)).await;
    let expected = o.limit(&above, o.value).await;
    // Reported with its fillable zero bytes as nonzero, at 12 gas, run at the limit's
    // margin.
    let fill = 12 * fillable(&above, &[o.refund()]);
    let filled = o.limit_with(&above, o.value, fill).await;
    let allowance = filled - expected;
    let mut required = 0;
    for gas_limit in [q.gas_limit, expected - 3] {
        let refused = o.check_at(&above, gas_limit).await.err();
        let Some(Refusal::GasLimitTooLow { required: r }) = refused else {
            panic!("{refused:?}")
        };
        assert!(
            r.abs_diff(expected + allowance) <= 2,
            "required {r}, expected {expected} + {allowance}"
        );
        required = r;
    }
    // A limit priced for exactly the batch's passes; one gas less does not.
    let exact = required - allowance;
    let refused = o.check_at(&above, exact - 1).await.err();
    assert!(
        matches!(refused, Some(Refusal::GasLimitTooLow { .. })),
        "{refused:?}"
    );
    o.check_at(&above, exact).await.unwrap();
    // Re-signed with fewer zero bytes in R, at the `required` reported, it passes.
    let refunding = |r| {
        let mut calls = o.batch(o.repay(r));
        calls.push(call(swallower, U256::ZERO, vec![]));
        Batch(calls, o.value, vec![&o.k], None)
    };
    let round = U256::from(1u64 << 58);
    let zeroed = o.authorize(&refunding(round), Some(&twice)).await;
    let refused = o.check_at(&zeroed, q.gas_limit).await.err();
    let Some(Refusal::GasLimitTooLow { required }) = refused else {
        panic!("{refused:?}")
    };
    let filled = refunding(round + U256::from(0x0101_0101_0101_0101u64));
    let filled = o.authorize(&filled, Some(&twice)).await;
    o.check_at(&filled, required).await.unwrap();

    let data = o.authorize(&b, Some(&q.call_gas)).await;
    let limit = o.limit(&data, o.value).await;
    let hash = o
        .send(&o.request_at(&data, q.gas_limit).await)
        .await
        .transaction_hash;
    let tx = o.tx(hash).await;
    let sent = tx.inner.gas_limit();
    assert!(
        sent.abs_diff(limit) <= 2,
        "sent at {sent}, expected {limit}"
    );
    let slot = |i: u64| o.owner.get_storage_at(swallower, U256::from(i));
    assert_eq!(
        slot(0).await.unwrap(),
        U256::ONE,
        "the swallowed call failed"
    );
    let got = slot(1).await.unwrap();
    let last = *q.call_gas.last().unwrap();
    assert!(got >= U256::from(last), "it got less than its floor");
    // The batch again, on the wallet it created, by a key with no session there: its
    // link no longer signs it in.
    let stranger = PrivateKeySigner::random();
    let again = Batch(b.0.clone(), b.1, vec![&stranger], None);
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: o.authorize(&again, None).await,
    };
    let refused = draft
        .quote_with(&o.relayer, &o.config(), owing_nothing)
        .await
        .err();
    let no_sign_in = matches!(refused, Some(Refusal::SignInMissing));
    assert!(no_sign_in, "{refused:?}");
}

/// An existing wallet signing in: two admin signers at quorum are quoted at least
/// their run's limit, and they and one signer each land at their quoted limit. Below
/// quorum, with no login, a native refund alone, a repay batch, and an ERC-20 transfer
/// with its refund, a session batch, are signed by live sessions alone: each quoted
/// at least its run's limit, the session rules' check included, and within 45k of it,
/// and lands at its quoted limit.
#[tokio::test]
async fn session_batches_are_quoted_within_the_gas_margin() {
    let o = Onboarding::new(true).await;
    let ([k2, k3, k4], token, leaves) = o.sessions().await;
    let r = U256::from(CLAIMED / 100);
    let paid = |r| o.signing_in(2, vec![o.repay(r)]);
    let b = Batch(paid(r), o.value, vec![&o.k, &k2], None);
    let q = o.quote_with(&o.config(), &b).await;
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    let run = o.limit(&data, o.value).await;
    assert!(q.gas_limit >= run, "{} for {run}", q.gas_limit);
    // Signed with a refund of fewer zero bytes than quoted: the quote overshoots the
    // run by the zero bytes left in R, the signatures, `at` and the deadline, at 12 gas
    // run at the limit's margin, and by the login's gas refund, which the draft's
    // reverted run does not get.
    let signed_r = r + U256::from(0x0101_0101_0101u64);
    let signed = Batch(paid(signed_r), o.value, vec![&o.k, &k2], None);
    let data = o.authorize(&signed, Some(&q.call_gas)).await;
    let fill = 12 * fillable(&data, &[signed_r]);
    let run = o.limit(&data, o.value).await;
    let filled = o.limit_with(&data, o.value, fill).await - run;
    let overshoot = q.gas_limit.saturating_sub(run);
    assert!(overshoot >= filled, "{overshoot} for {filled}");
    // R's zero bytes leave the quote unchanged: the draft runs them cheaper by as much.
    let q2 = o.quote_with(&o.config(), &signed).await;
    assert_eq!((q2.gas_limit, &q2.call_gas), (q.gas_limit, &q.call_gas));
    // So do the deadline's: one of no zero bytes is quoted as the draft's.
    let draft = o.authorize(&b, None).await;
    let (mut message, authorization) =
        ExecuteMessage::from_authorized_data(&draft).unwrap();
    message.deadline = U48::from(0x0101_0101_0101u64);
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: message.authorized_data(authorization),
    };
    let q3 = draft
        .quote_with(&o.relayer, &o.config(), owing_nothing)
        .await
        .unwrap();
    assert_eq!((q3.gas_limit, &q3.call_gas), (q.gas_limit, &q.call_gas));
    o.send(&o.request_at(&data, q.gas_limit).await).await;

    let proof = |max: u128, leaf| CallProof {
        maxValue: U256::from(max),
        proof: vec![leaf],
    };
    let (refund, to_token) = (proof(CLAIMED, leaves[1]), proof(0, leaves[0]));
    let transfer = transferCall::new((o.relayer_address, U256::ONE)).abi_encode();
    let calls = vec![call(token, U256::ZERO, transfer.clone()), o.repay(r)];
    let one = Batch(o.signing_in(3, vec![o.repay(r)]), o.value, vec![&o.k], None);
    let q = o.quote_with(&o.config(), &one).await;
    assert!(r >= q.min_refund, "the fixture underpays");
    let data = o.authorize(&one, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    // Below quorum a call of the wallet is an admin operation, so no login.
    let below = |calls, k, proofs| Batch(calls, U256::ZERO, vec![k], Some(proofs));
    let cases = [
        below(vec![o.repay(r)], &k3, vec![refund.clone()]),
        below(calls, &k4, vec![to_token, refund]),
    ];
    for b in &cases {
        let q = o.quote_with(&o.config(), b).await;
        let data = o.authorize(b, Some(&q.call_gas)).await;
        let run = o.limit(&data, U256::ZERO).await;
        let over = q.gas_limit.checked_sub(run);
        assert!(
            over.is_some_and(|g| g < 45_000),
            "{} for {run}",
            q.gas_limit
        );
        o.send(&o.request_at(&data, q.gas_limit).await).await;
    }
    // A refund drafted at 0 and signed at R: the quote covers sending value.
    let at_quorum = |calls| Batch(o.signing_in(4, calls), o.value, vec![&o.k], None);
    let q = o
        .quote_with(&o.config(), &at_quorum(vec![o.repay(U256::ZERO)]))
        .await;
    let data = o
        .authorize(&at_quorum(vec![o.repay(r)]), Some(&q.call_gas))
        .await;
    o.check_at(&data, q.gas_limit).await.unwrap();
    let unpaid = at_quorum(vec![call(token, U256::ZERO, transfer)]);
    let refused = o.try_quote(&o.config(), &unpaid).await.err();
    assert!(
        matches!(refused, Some(Refusal::RefundMissing)),
        "{refused:?}"
    );
}

/// A batch whose cuts anvil bills at their EIP-7623 calldata floor, which hides what they
/// execute, is quoted less than the whole run for each call, and lands at its quote.
#[tokio::test]
async fn a_batch_with_cuts_at_their_calldata_floor_lands_at_its_quote() {
    let mut o = Onboarding::new(true).await;
    o.login_gas = o.config().max_gas_limit;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let wide = call(Address::repeat_byte(0x55), U256::ZERO, vec![0xff; 40_000]);
    let r = U256::from(CLAIMED / 10);
    let b = Batch(
        o.signing_in(2, vec![wide, o.repay(r)]),
        o.value,
        vec![&o.k],
        None,
    );
    let data = o.authorize(&b, None).await;
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: data.clone(),
    };
    let q = draft
        .quote_with(&o.relayer, &o.config(), owing_nothing)
        .await
        .unwrap();
    let run = o.simulated(&data, o.value).await.gas_used;
    // The floor of the wide call's bytes and of at most 2000 more.
    let floor = 21_000 + 40 * 40_000;
    assert!((floor..floor + 80_000).contains(&run), "{run}");
    assert!(q.call_gas.iter().all(|&g| g < run), "{q:?} of {run}");
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
}

/// Floors far beyond the run's margin, on the create path and then on the wallet it
/// created, and the relayer lands each at the relay-time limit. On the wallet, the
/// same data one 64/63 factor of the highest floor's reserve below that limit reverts
/// `InsufficientCallGas`. On the create path, under EIP-7825's 2^24 gas, the run's
/// margin covers one factor, so the least gas it runs at is shown above the highest
/// floor's whole depth-4 reserve instead, and the limit at least the margin's 50 000
/// above that least gas.
#[tokio::test]
async fn a_large_call_gas_lands_at_the_relay_time_limit() {
    let mut o = Onboarding::new(true).await;
    o.login_gas = o.config().max_gas_limit;
    let r = U256::from(CLAIMED / 10);
    let onboarding = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let repay = Batch(o.signing_in(2, vec![o.repay(r)]), o.value, vec![&o.k], None);
    // On the wallet, far enough beyond the run that the reserve outgrows its margin.
    for (b, least) in [(onboarding, 0), (repay, 8_000_000)] {
        let quoted = o.quote_with(&o.config(), &b).await.call_gas;
        let floors: Vec<_> = quoted.iter().map(|g| (8 * g).max(least)).collect();
        let data = o.authorize(&b, Some(&floors)).await;
        let limit = o.limit(&data, b.1).await;
        let call_gas = *floors.iter().max().unwrap();
        let create = o.path().await.is_some();
        let tx = o.outer(&data, b.1).await;
        let mut at_least = 0;
        if create {
            let tx = TransactionRequest { gas: None, ..tx };
            let least = o.relayer.estimate_gas(tx).await.unwrap();
            let reserve = reserve(call_gas, true);
            assert!(least > reserve, "{least} within {reserve}");
            at_least = least + 50_000;
        } else {
            let short = limit - reserve(call_gas, false) / 64;
            let e = o.relayer.call(tx.with_gas_limit(short)).await.unwrap_err();
            let revert = e.as_error_resp().and_then(|r| r.as_revert_data());
            let revert = revert.unwrap_or_default();
            assert_eq!(
                revert[..4],
                IWebWallet::InsufficientCallGas::SELECTOR,
                "{e}"
            );
        }
        let hash = o
            .send(&o.request_at(&data, limit + 2).await)
            .await
            .transaction_hash;
        let sent = o.tx(hash).await.inner.gas_limit();
        // On the create path, the margin's 50 000 above what the outer frames keep.
        assert!(sent >= at_least, "sent at {sent}, under {at_least}");
        assert!(
            sent.abs_diff(limit) <= 2,
            "sent at {sent}, expected {limit}"
        );
    }
}

/// The zero bytes a client may fill when it signs `data` with `refunds`: in them, the
/// signatures, and the six bytes of `at` and of the deadline.
fn fillable(data: &Bytes, refunds: &[U256]) -> u64 {
    let (message, authorization) = ExecuteMessage::from_authorized_data(data).unwrap();
    let zeros = |b: &[u8]| b.iter().filter(|&&b| b == 0).count() as u64;
    let signatures = authorization.signatures.iter().map(|s| zeros(&s.signature));
    let refunds = refunds.iter().map(|r| zeros(&r.to_be_bytes::<32>()));
    let stamps = [message.at, message.deadline].map(|t| zeros(&t.to_be_bytes::<6>()));
    signatures.sum::<u64>() + refunds.sum::<u64>() + stamps.iter().sum::<u64>()
}

/// An existing factory wallet signing in relays as the create path does. A release
/// outside the supported set is refused, for it and on the create path, created or
/// not. Its release changed while queued, it keeps its id and fails at its send. Its
/// code replaced by one that skips the refund after its send is broadcast, it costs
/// the relayer that send's gas and the fronted login fee.
#[tokio::test]
async fn an_existing_wallet_relays_and_a_skipped_refund_costs_gas_and_value() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(U256::from(CLAIMED / 100));
    let batch = |n| {
        Batch(
            o.signing_in(n, vec![refund.clone()]),
            o.value,
            vec![&o.k],
            None,
        )
    };
    let b = batch(2);
    let q = o.quote_with(&o.config(), &b).await;
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    let request = o.request_at(&data, q.gas_limit).await;
    assert_eq!(request.create, None);
    let factory = WalletFactory::new(o.stack.factory, &o.owner);
    let id_node = B256::repeat_byte(0xa2);
    let wallet = factory.walletAddress(o.stack.platform, id_node, U256::ZERO);
    let wallet = wallet.call().await.unwrap();
    mined!(factory.createWallet(o.stack.platform, id_node, U256::ZERO));
    let version = o.stack.release.version;
    let unsupported = Config {
        supported_releases: vec![version + 1],
        ..o.config()
    };
    // On the create path: a new wallet's release from `latest`.
    let (platform_id, new) = (o.stack.platform, B256::repeat_byte(0xa3));
    let new_wallet = factory.walletAddress(platform_id, new, U256::ZERO);
    let (new_wallet, salt) = (new_wallet.call().await.unwrap(), U256::ZERO);
    let path = |id_node| {
        Some(Create {
            platform_id,
            id_node,
            salt,
        })
    };
    for (wallet, create) in [(o.wallet, None), (wallet, None), (new_wallet, path(new))] {
        let request = Request {
            wallet,
            create,
            ..request.clone()
        };
        let refused = request
            .check_with(&o.relayer, &unsupported, owing_nothing)
            .await
            .err();
        let named = matches!(refused, Some(Refusal::UnsupportedRelease { version: v }) if v == version);
        assert!(named, "{wallet}: {refused:?}");
    }
    o.send(&request).await;

    // Queued, then moved to a release 2 outside the supported set: relayed again it
    // keeps its id, and its send fails unsent.
    let data = o.authorize(&batch(3), Some(&q.call_gas)).await;
    let queued = o.request_at(&data, q.gas_limit).await;
    let moved = db("moved");
    let r = o.start(&moved).await.unwrap();
    let id = r.relay(&queued).await.unwrap();
    // Its row is the wallet's genesis identity, read from the wallet.
    let ledger = rusqlite::Connection::open(&moved).unwrap();
    let sql = "SELECT platform, id_node FROM identities WHERE id = ?1";
    let row = |r: &rusqlite::Row| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?));
    let charged = ledger.query_row(sql, [&id[..]], row).unwrap();
    let genesis = (o.create.platform_id.to_vec(), o.create.id_node.to_vec());
    assert_eq!(charged, genesis, "not its genesis identity");
    let (s, artifacts) = (o.stack, Artifacts::embedded());
    let deploy = async |name: &str, args: Vec<u8>| {
        let code = artifacts.bytecode(name).unwrap();
        deploy_with_ctor(&o.owner, &code, &args, "", None)
            .await
            .unwrap()
    };
    let (admin, rules) = (
        deploy("IdentityAdmin", vec![]).await,
        deploy("SessionRules", vec![]).await,
    );
    let args = (s.factory, s.wallet_registry, 2u64, admin, rules).abi_encode_params();
    let release = deploy("WebWallet", args).await;
    mined!(factory.publish(release));
    // The created wallet on the create path: its own release, not `latest`.
    let created = Request {
        wallet,
        create: path(id_node),
        ..request.clone()
    };
    let refused = created
        .check_with(&o.relayer, &unsupported, owing_nothing)
        .await
        .err();
    let own = matches!(refused, Some(Refusal::UnsupportedRelease { version: 1 }));
    assert!(own, "{refused:?}");
    let moved = U256::from(2) << 160 | U256::from_be_slice(release.as_slice());
    let slot = o.owner.get_storage_at(o.wallet, RELEASE_SLOT.into()).await;
    let at = |word: U256| {
        o.owner
            .anvil_set_storage_at(o.wallet, RELEASE_SLOT.into(), word.into())
    };
    let slot = slot.unwrap();
    at(moved).await.unwrap();
    assert_eq!(r.relay(&queued).await.unwrap(), id, "a new id");
    r.tick().await.unwrap();
    let report = r.status(id).await.unwrap();
    let gated = matches!(
        report.status,
        Status::Failed(Refusal::UnsupportedRelease { version: 2 })
    );
    assert!(gated && report.tx_hashes.is_empty(), "{:?}", report.status);
    at(slot).await.unwrap();

    // The same batch at the wallet's next nonce, with a login of its own.
    let data = o.authorize(&batch(4), Some(&q.call_gas)).await;
    let r = o.start(&db("skipped")).await.unwrap();
    let id = r
        .relay(&o.request_at(&data, q.gas_limit).await)
        .await
        .unwrap();
    let (before, held, debt) = (
        o.owner.get_balance(o.relayer_address).await.unwrap(),
        o.owner.get_balance(o.wallet).await.unwrap(),
        r.debt().unwrap(),
    );
    o.owner.anvil_set_auto_mine(false).await.unwrap();
    r.tick().await.unwrap();
    let sent = matches!(r.status(id).await.unwrap().status, Status::Sent);
    assert!(sent, "not broadcast before the code changed");
    o.set_code(o.wallet, "00").await;
    let report = o.settle(&r, id, included).await; // lands, without the refund
    let tx = o.tx(report.tx_hashes[0]).await;
    assert_eq!(tx.inner.value(), o.value, "not the login's fee fronted");
    let receipt = o.owner.get_transaction_receipt(report.tx_hashes[0]).await;
    let receipt = receipt.unwrap().unwrap();
    let gas = gas_cost(&receipt);
    let after = o.owner.get_balance(o.relayer_address).await.unwrap();
    let lost = gas + o.value;
    assert_eq!(before - after, lost, "not the send's gas and value");
    r.tick().await.unwrap();
    assert_eq!(r.debt().unwrap() - debt, lost, "not charged them");
    assert_eq!(
        o.owner.get_balance(o.wallet).await.unwrap(),
        held + o.value,
        "the refund was paid"
    );
}

#[tokio::test]
#[ignore = "forks https://sepolia.base.org"]
async fn the_quote_bounds_the_l1_fee_on_a_base_sepolia_fork() {
    let fork = Anvil::new()
        .fork("https://sepolia.base.org")
        .chain_id(84_532)
        .args(["--network", "optimism"]); // mines the fork's extraData
    let o = Onboarding::on(fork, true).await;
    let op_stack = Config {
        l1_fee: L1Fee::OpStack,
        fee_params: FeeParams::Header,
        ..o.config()
    };
    let b = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let q = o.quote_with(&op_stack, &b).await;
    assert!(q.l1_fee_bound > U256::ZERO);
    assert!(q.min_refund > U256::from(q.gas_limit) * U256::from(q.max_fee_per_gas));
}

/// However high the tip, a quote's fee cap is at most a send's: M × the base fee grown
/// over the quote's validity, and at least that grown over the validity and the window.
#[tokio::test]
async fn a_high_tip_is_quoted_at_most_a_sends_cap() {
    let o = Onboarding::new(true).await;
    let at = |max_fee_percent| Config {
        max_fee_percent,
        ..o.config()
    };
    for _ in 0..10 {
        let tipped = TransactionRequest::default()
            .with_to(Address::repeat_byte(1))
            .with_max_priority_fee_per_gas(1_000_000_000_000)
            .with_max_fee_per_gas(2_000_000_000_000);
        let sent = o.owner.send_transaction(tipped).await.unwrap();
        sent.get_receipt().await.unwrap();
    }
    let b = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let latest = o.owner.get_block_by_number(Default::default()).await;
    let base = latest.unwrap().unwrap().header.base_fee_per_gas.unwrap();
    let grow = |blocks| relayer::config::Eip1559::L1.grow(base.into(), blocks);
    let q = o.quote_with(&at(1000), &b).await;
    assert_eq!(
        q.max_fee_per_gas,
        grow(10) * 1000 / 100,
        "not capped at M × the grown base fee"
    );
    // At M = 100% the cap is under the base fee grown over the validity and the window.
    let q = o.quote_with(&at(100), &b).await;
    assert_eq!(q.max_fee_per_gas, grow(15), "not at the floor");
    // Under the cap, the floor and the tip every block of the last 10 paid.
    let q = o.quote_with(&at(u64::MAX), &b).await;
    let tip = 1_000_000_000_000;
    assert_eq!(
        q.max_fee_per_gas,
        grow(15) + tip,
        "not the floor and the tip"
    );
}

/// Reverts unless the block's timestamp is above the word it is called with.
const AFTER: &str = "5f354211600a575f5ffd5b00";

/// A draft runs in a block at the end of the inclusion window: a call that needs a
/// later block reverts its quote.
#[tokio::test]
async fn a_draft_runs_at_the_end_of_the_inclusion_window() {
    let o = Onboarding::new(true).await;
    let probe = Address::repeat_byte(0x7e);
    o.set_code(probe, AFTER).await;
    let late = o.now().await + o.config().inclusion_window.as_secs();
    let quote = async |after: u64| {
        let mut calls = o.onboarding();
        calls.push(call(probe, U256::ZERO, U256::from(after).to_be_bytes_vec()));
        let b = Batch(calls, o.value, vec![&o.k], None);
        o.try_quote(&o.config(), &b).await
    };
    quote(late - 1).await.unwrap();
    let refused = quote(late).await;
    assert!(
        matches!(refused, Err(Refusal::Reverted { .. })),
        "{refused:?}"
    );
}

/// An existing wallet's batch without a login, signed by a key with no session there,
/// is refused, quoted or relayed; signed by its live session it is a repay batch,
/// above whose gas cap it is `GasLimitTooHigh`. Signed in again in its own batch by a
/// live session, the login addressed to `address(0)`, the wallet itself, adds the new
/// key's session and the batch lands.
#[tokio::test]
async fn an_existing_wallet_is_relayed_signing_in_again_or_by_a_live_session() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let stranger = PrivateKeySigner::random();
    let plain = Batch(vec![refund.clone()], U256::ZERO, vec![&stranger], None);
    let refused = o.try_quote(&o.config(), &plain).await.err();
    assert!(
        matches!(refused, Some(Refusal::SignInMissing)),
        "{refused:?}"
    );
    let data = o.authorize(&plain, Some(&[CALL_GAS])).await;
    let refused = o.check_at(&data, GAS_LIMIT).await.err();
    assert!(
        matches!(refused, Some(Refusal::SignInMissing)),
        "{refused:?}"
    );
    let live = Batch(vec![refund.clone()], U256::ZERO, vec![&o.k], None);
    let data = o.authorize(&live, Some(&[CALL_GAS])).await;
    let refused = o.check_at(&data, GAS_LIMIT).await.err();
    let max = o.config().repay_gas_limit;
    let capped = matches!(refused, Some(Refusal::GasLimitTooHigh { max: m }) if m == max);
    assert!(capped, "{refused:?}");
    let fresh = key_of(&PrivateKeySigner::random());
    let login = Execution {
        target: Address::ZERO,
        ..o.login(&fresh, 2)
    };
    let b = Batch(vec![login, refund], o.value, vec![&o.k], None);
    let q = o.quote_with(&o.config(), &b).await;
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    let wallet = IWebWallet::new(o.wallet, &o.owner);
    let session = wallet.sessionOf(fresh).call().await.unwrap();
    assert!(session.byProof, "no session by login");
}

/// A live session's batch that links another identity to its wallet may take
/// `login_gas` over `session_gas_limit`, at most `max_gas_limit`, and fills no window of
/// its identity's session gas: it lands over both, and the identity is linked.
#[tokio::test]
async fn a_live_sessions_link_has_room_for_a_proof() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let link = Batch(vec![o.link(1), refund], o.value, vec![&o.k], None);
    let capped = |max_gas_limit| Config {
        max_gas_limit,
        session_gas_limit: 100_000,
        repay_gas_limit: 100_000,
        per_node: "100K/1h".parse().unwrap(),
        ..o.config()
    };
    let config = capped(o.config().max_gas_limit);
    let q = o.quote_with(&config, &link).await;
    let low = q.gas_limit - 10_000; // a dummy signature's zero bytes vary
    let over = o.try_quote(&capped(low), &link).await;
    let named = matches!(over, Err(Refusal::GasLimitTooHigh { max }) if max == low);
    assert!(named, "{over:?}");
    let data = o.authorize(&link, Some(&q.call_gas)).await;
    let path = db("link");
    let r = Relayer::start(o.relayer.clone(), config, &path).await;
    let r = r.unwrap();
    let most = 100_000 + o.config().login_gas;
    let over = r.relay(&o.request_at(&data, most + 1).await).await;
    let named = matches!(over, Err(Refusal::GasLimitTooHigh { max }) if max == most);
    assert!(named, "{over:?}");
    let request = o.request_at(&data, q.gas_limit).await;
    let id = r.relay(&request).await.unwrap();
    o.settle(&r, id, included).await;
    let linked = keccak256((o.stack.platform, identity(1).0).abi_encode());
    let wallet = IWebWallet::new(o.wallet, &o.owner);
    assert!(wallet.isLinked(linked).call().await.unwrap(), "not linked");
}

/// A person who lost a wallet takes an identity off it from their new one: the login
/// that removes the old wallet's sessions has the same room there.
#[tokio::test]
async fn a_login_on_another_wallet_has_room_for_a_proof() {
    let mut o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let (lost, key, version) = (o.wallet, key_of(&o.k), o.version);
    o.other_identity(1).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let none = Bytes::new();
    let remove = stub_payload(&StubPayload {
        ceremonyVersion: 1,
        operationDomain: REMOVE_SESSIONS_DOMAIN,
        authorizationNonce: B256::repeat_byte(9),
        transactionData: transaction_data(o.chain_id, lost, o.wallet, &none, &admin()),
    });
    let remove = (o.stack.platform, version, remove, admin());
    let remove = IWebWallet::removeSessionsByLoginCall::new(remove).abi_encode();
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let calls = vec![call(lost, o.value, remove), refund];
    let b = Batch(calls, o.value, vec![&o.k], None);
    let config = Config {
        session_gas_limit: 100_000,
        ..o.config()
    };
    let q = o.quote_with(&config, &b).await;
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    let lost = IWebWallet::new(lost, &o.owner);
    let session = lost.sessionOf(key).call().await.unwrap();
    assert_eq!(session.identity, B256::ZERO, "its session is live");
}

/// A batch that creates its wallet has room for one login more than it carries.
#[tokio::test]
async fn a_batch_that_creates_its_wallet_has_room_for_one_login_more() {
    let o = Onboarding::new(true).await;
    assert_eq!(o.room(&o.onboarding(), Some(o.create)).await, 2);
}

/// A `create` for a wallet that exists, before its first session or after, adds no room.
#[tokio::test]
async fn a_create_for_a_wallet_that_exists_adds_no_room() {
    let o = Onboarding::new(true).await;
    let factory = WalletFactory::new(o.stack.factory, &o.owner);
    let c = &o.create;
    mined!(factory.createWallet(c.platform_id, c.id_node, c.salt));
    for create in [Some(o.create), None] {
        assert_eq!(o.room(&o.onboarding(), create).await, 1, "{create:?}");
    }
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let again = o.signing_in(2, vec![refund]);
    assert_eq!(o.room(&again, Some(o.create)).await, 1);
}

/// Every kind of batch refunds its whole cost: its gas limit and its second step's at the
/// relay's fee floor, the value it fronts and its identity's debt. Without a refund it is
/// refused, quoted or relayed; with a wei less, too; with exactly that it passes.
#[tokio::test]
async fn every_kind_of_batch_refunds_its_whole_cost() {
    let o = Onboarding::new(true).await;
    let none = U256::ZERO;
    let refunded = async |name: &str, calls: &[Execution], value, key, debt| {
        let with = |refund: Option<U256>| {
            let refund = refund.map(|r| o.repay(r));
            let calls = calls.iter().cloned().chain(refund).collect();
            Batch(calls, value, vec![key], None)
        };
        let ample = with(Some(value + U256::from(CLAIMED / 100)));
        let q = o.quote_with(&o.config(), &ample).await;
        let check = async |refund: Option<U256>| {
            let b = with(refund);
            let data = o.authorize(&b, Some(&q.call_gas[..b.0.len()])).await;
            let request = o.request_at(&data, q.gas_limit).await;
            let terms = |_| {
                Ok(relayer::check::Terms {
                    debt,
                    ..Default::default()
                })
            };
            request.check_with(&o.relayer, &o.config(), terms).await
        };
        for refused in [
            o.try_quote(&o.config(), &with(None)).await.err(),
            check(None).await.err(),
        ] {
            let missing = matches!(refused, Some(Refusal::RefundMissing));
            assert!(missing, "{name}: {refused:?}");
        }
        let head = o.owner.get_block_by_number(Default::default()).await;
        let base = head.unwrap().unwrap().header.base_fee_per_gas.unwrap();
        let floor = relayer::config::Eip1559::L1.grow(base.into(), 5);
        let gas = U256::from(q.gas_limit + q.root_gas) * U256::from(floor);
        let least = value + gas + debt;
        let low = check(Some(least - U256::ONE)).await;
        let named = matches!(low, Err(Refusal::RefundTooLow { required, .. }) if required == least);
        assert!(named, "{name}, {least} required: {low:?}");
        let exact = check(Some(least)).await;
        assert!(exact.is_ok(), "{name}: {exact:?}");
    };
    let first = &o.onboarding()[..3];
    refunded("a first sign-in, creating", first, o.value, &o.k, none).await;
    let factory = WalletFactory::new(o.stack.factory, &o.owner);
    let c = &o.create;
    mined!(factory.createWallet(c.platform_id, c.id_node, c.salt));
    refunded("a first sign-in, created", first, o.value, &o.k, none).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    o.owner.evm_mine(None).await.unwrap();
    let k2 = PrivateKeySigner::random();
    let login = [o.login(&key_of(&k2), 2)];
    refunded("a new device's sign-in", &login, o.value, &k2, none).await;
    let other = [call(Address::repeat_byte(0x33), none, vec![])];
    refunded("a session batch", &other, none, &o.k, none).await;
    refunded("a repay", &[], none, &o.k, U256::from(1_000)).await;
    let delay = IWebWallet::setRootDelayCall::new((5,)).abi_encode();
    let queue = IWebWallet::queueRootCall::new((delay.into(),)).abi_encode();
    let queue = [call(o.wallet, none, queue)];
    refunded("a batch with a second step", &queue, none, &o.k, none).await;
}

/// A sign-in has room for as many logins as its wallet's threshold, and one link or
/// removal beside them, however many it carries: `(threshold, logins, links, room)`. Up
/// to that room it lands.
#[tokio::test]
async fn a_sign_in_has_room_for_its_wallets_threshold_of_logins_and_one_more() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let accounts = o.every_platform().await;
    let config = o.config();
    for (n, (threshold, logins, links, room)) in (0x40..).zip([
        (1, 1, 0, 1),
        (1, 1, 1, 2),
        (1, 4, 0, 2),
        (2, 2, 1, 3),
        (3, 3, 0, 3),
        (3, 3, 1, 4),
        (3, 3, 2, 4),
        (4, 4, 0, 4),
        (4, 4, 1, 5),
        (4, 4, 2, 5),
    ]) {
        let row = format!("{logins} logins and {links} links at {threshold}");
        o.raise_threshold(&accounts, threshold).await;
        let keys: Vec<_> = (0..logins).map(|_| PrivateKeySigner::random()).collect();
        let other = |i: u8| o.link_of((o.stack.platform, 3 + u16::from(i)), n + 0x40 * i);
        let b = o.signing_in_with(&accounts, &keys, (0..links).map(other).collect());
        let q = o.quote_with(&config, &b).await;
        let data = o.authorize(&b, Some(&q.call_gas)).await;
        let over = o.check_at(&data, config.max_gas_limit).await;
        let most = config.session_gas_limit + room * config.login_gas;
        let named = matches!(over, Err(Refusal::GasLimitTooHigh { max }) if max == most);
        assert!(named, "{row}, over {most}: {over:?}");
        if logins as u64 + u64::from(links) <= room {
            o.send(&o.request_at(&data, q.gas_limit).await).await;
            for key in &keys {
                let session = o.at().sessionOf(key_of(key)).call().await.unwrap();
                assert!(session.admin, "{row}: no session");
            }
        }
    }
}

/// A new device's passkeys, whose long signatures hold the first cuts of the batch at
/// their calldata floor, are quoted call by call: beside the same logins of address
/// keys, only the longer signatures and their checks.
#[tokio::test]
async fn a_sign_in_of_passkeys_is_priced_call_by_call() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let accounts = o.every_platform().await;
    o.raise_threshold(&accounts, 4).await;
    let keys: Vec<_> = (0..4).map(|_| PrivateKeySigner::random()).collect();
    let b = o.signing_in_with(&accounts, &keys, vec![]);
    let addresses = o.quote_with(&o.config(), &b).await;
    let passkeys = (1..=4).map(|n| Bytes::from([n; 64])).collect::<Vec<_>>();
    let b = o.logging_in(&accounts, &passkeys, &keys, vec![]);
    let data = o.authorize(&b, None).await;
    let (message, mut signed) = ExecuteMessage::from_authorized_data(&data).unwrap();
    for (s, key) in signed.signatures.iter_mut().zip(&passkeys) {
        (s.key, s.signature) = (key.clone(), vec![1; 700].into());
    }
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: message.authorized_data(signed),
    };
    let q = draft
        .quote_with(&o.relayer, &o.config(), owing_nothing)
        .await;
    let q = q.unwrap();
    // 635 bytes more of each signature at a token's 40 gas and a WebAuthn check, 45k, and
    // the new session's longer key, 70k.
    let most = addresses.gas_limit + 4 * (45_000 + 70_000);
    assert!(q.gas_limit <= most, "{q:?}, over {most}");
}

/// Only a live session's link to its own wallet has that room: another contract's
/// `linkIdentity` leaves its batch at `session_gas_limit`, a stranger's link is no
/// session batch, and an identity's debt is owed before its link.
#[tokio::test]
async fn a_link_that_proves_nothing_has_a_session_batchs_gas() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let linked = |link| vec![link, refund.clone()];
    let config = Config {
        session_gas_limit: 100_000,
        ..o.config()
    };
    let other = Address::repeat_byte(0x70); // returns true to any call
    o.set_code(other, "600160005260206000f3").await;
    let elsewhere = Execution {
        target: other,
        value: U256::ZERO,
        ..o.link(1)
    };
    let b = Batch(linked(elsewhere), U256::ZERO, vec![&o.k], None);
    let refused = o.try_quote(&config, &b).await;
    let session = matches!(refused, Err(Refusal::GasLimitTooHigh { max: 100_000 }));
    assert!(session, "{refused:?}");
    let stranger = PrivateKeySigner::random();
    let b = Batch(linked(o.link(1)), o.value, vec![&stranger], None);
    let refused = o.try_quote(&config, &b).await;
    let stranger = matches!(refused, Err(Refusal::SignInMissing));
    assert!(stranger, "{refused:?}");
    let b = Batch(linked(o.link(1)), o.value, vec![&o.k], None);
    let draft = Draft {
        wallet: o.wallet,
        create: None,
        data: o.authorize(&b, None).await,
    };
    let debt = U256::ONE;
    let owing = |_| {
        Ok(relayer::check::Terms {
            debt,
            ..Default::default()
        })
    };
    let owed = draft.quote_with(&o.relayer, &o.config(), owing).await;
    let owes = matches!(owed, Err(Refusal::DebtOwed { debt: d }) if d == debt);
    assert!(owes, "{owed:?}");
}

/// Where onboarding is closed, a wallet that never had a session gets no sign-in, with
/// code or without. Another's is capped at `login_gas` over `session_gas_limit`, closed
/// or not.
#[tokio::test]
async fn while_closed_only_a_wallet_that_had_a_session_signs_in() {
    let o = Onboarding::new(true).await;
    let capped = |relay_onboarding, limit| Config {
        relay_onboarding,
        session_gas_limit: 1,
        login_gas: limit - 1,
        ..o.config()
    };
    let closed = capped(false, o.config().max_gas_limit);
    let onboarding = Batch(o.onboarding(), o.value, vec![&o.k], None);
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let login = Batch(o.signing_in(2, vec![refund]), o.value, vec![&o.k], None);
    let refused = async |b: &Batch<'_>| {
        let quoted = o.try_quote(&closed, b).await;
        let closed = matches!(quoted, Err(Refusal::OnboardingClosed));
        assert!(closed, "{quoted:?}");
    };
    refused(&onboarding).await;
    let factory = WalletFactory::new(o.stack.factory, &o.owner);
    let create = &o.create;
    mined!(factory.createWallet(create.platform_id, create.id_node, create.salt));
    refused(&onboarding).await;
    refused(&login).await;
    o.quote_with(&o.config(), &onboarding).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let gas = o.quote_with(&closed, &login).await.gas_limit;
    let low = gas - 10_000; // a dummy signature's zero bytes vary
    for relayed in [false, true] {
        let over = o.try_quote(&capped(relayed, low), &login).await;
        let named = matches!(over, Err(Refusal::GasLimitTooHigh { max }) if max == low);
        assert!(named, "{over:?}");
    }
}

/// A session added by a batch signs nothing at its block's time, and signs from the
/// next second.
#[tokio::test]
async fn a_session_signs_from_the_second_after_its_block() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let k2 = PrivateKeySigner::random();
    let wallet = IWebWallet::new(o.wallet, &o.owner);
    let session = wallet.sessionOf(key_of(&o.k)).call().await.unwrap();
    let add = (session.identity, key_of(&k2), admin());
    let add = call(
        o.wallet,
        U256::ZERO,
        IWebWallet::addSessionCall::new(add).abi_encode(),
    );
    let b = Batch(vec![add], U256::ZERO, vec![&o.k], None);
    o.land(&o.authorize(&b, Some(&[CALL_GAS])).await, U256::ZERO)
        .await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let by_k2 = Batch(vec![refund], U256::ZERO, vec![&k2], None);
    let check = async || {
        let data = o.authorize(&by_k2, Some(&[CALL_GAS])).await;
        o.check_at(&data, GAS_LIMIT).await.err()
    };
    let early = check().await;
    assert!(matches!(early, Some(Refusal::SignInMissing)), "{early:?}");
    o.owner.evm_mine(None).await.unwrap();
    let late = check().await;
    let max = o.config().repay_gas_limit;
    let live = matches!(late, Some(Refusal::GasLimitTooHigh { max: m }) if m == max);
    assert!(live, "{late:?}");
}

/// A new device signs in alone: its login at the head of the batch adds K2, K2 alone
/// signs the batch, and it is quoted and lands. After another call the same login
/// signs nothing.
#[tokio::test]
async fn a_new_devices_login_at_the_head_signs_its_batch() {
    let o = Onboarding::new(true).await;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let refund = o.repay(o.value + U256::from(CLAIMED / 100));
    let k2 = PrivateKeySigner::random();
    let login = o.login(&key_of(&k2), 2);
    let late = Batch(
        vec![refund.clone(), login.clone()],
        o.value,
        vec![&k2],
        None,
    );
    let data = o.authorize(&late, Some(&[CALL_GAS; 2])).await;
    let refused = o.check_at(&data, GAS_LIMIT).await.err();
    let unsigned = matches!(&refused, Some(r) if reverted(r, "ExecutionNotSigned"));
    assert!(unsigned, "{refused:?}");
    let b = Batch(vec![login, refund], o.value, vec![&k2], None);
    let q = o.quote_with(&o.config(), &b).await;
    let data = o.authorize(&b, Some(&q.call_gas)).await;
    o.send(&o.request_at(&data, q.gas_limit).await).await;
    let wallet = IWebWallet::new(o.wallet, &o.owner);
    let session = wallet.sessionOf(key_of(&k2)).call().await.unwrap();
    assert!(session.byProof, "no session by login");
}

/// A call that burns most of the run is quoted at most the whole run's gas, not its
/// own and a quarter; a batch of 15 calls is quoted per call, though its cuts together
/// use more than a block's gas, and one of over 15 the whole run's for each.
#[tokio::test]
async fn floors_are_at_most_the_run_and_the_run_past_15_calls() {
    let mut o = Onboarding::new(true).await;
    o.login_gas = o.config().max_gas_limit;
    o.land(&o.sign(&o.onboarding()).await, o.value).await;
    let burner = Address::repeat_byte(0xb0);
    o.set_code(burner, "62030d405b600190038060045700").await; // 200 000 loops
    let r = U256::from(CLAIMED / 10);
    // The quote and its run on the same draft: a dummy signature's zero bytes vary.
    let quoted = async |b: &Batch<'_>| {
        let data = o.authorize(b, None).await;
        let run = o.simulated(&data, b.1).await.gas_used;
        let (wallet, create) = (o.wallet, o.path().await);
        let draft = Draft {
            wallet,
            create,
            data,
        };
        (
            draft
                .quote_with(&o.relayer, &o.config(), owing_nothing)
                .await
                .unwrap(),
            run,
        )
    };
    let burn = call(burner, U256::ZERO, vec![]);
    let b = Batch(
        o.signing_in(2, vec![burn, o.repay(r)]),
        o.value,
        vec![&o.k],
        None,
    );
    let (q, run) = quoted(&b).await;
    assert_eq!(q.call_gas[1], run, "{:?}", q.call_gas);
    // The rest after 4M gas: anvil's block holds seven such cuts.
    o.set_code(burner, "620258005b600190038060045700").await;
    let (burn, empty) = (
        call(burner, U256::ZERO, vec![]),
        call(Address::repeat_byte(0x33), U256::ZERO, vec![]),
    );
    let batch = |empties: usize| {
        let mut calls = vec![empty.clone(); empties];
        calls.insert(0, burn.clone());
        calls.push(o.repay(r));
        Batch(o.signing_in(2, calls), o.value, vec![&o.k], None)
    };
    let (q, run) = quoted(&batch(12)).await; // fifteen calls: measured on its cuts
    assert!(q.call_gas[2..].iter().all(|&g| g < run / 10), "{q:?}");
    let (q, run) = quoted(&batch(13)).await;
    assert_eq!(q.call_gas, vec![run; 16]);
}

/// A session batch over `session_gas_limit`, and a repay batch quoted over
/// `repay_gas_limit`, are `GasLimitTooHigh`; one of an identity
/// that owes a debt is `DebtOwed`, quoted or relayed, and a repay batch's quote shows
/// the debt. A repay batch, refund calls alone, whose refund covers its gas and the
/// debt, clears it; then the identity's session batches are taken until its window
/// of their gas is full.
#[tokio::test]
async fn a_debt_is_repaid_before_session_batches_fill_their_window() {
    let o = Onboarding::new(true).await;
    let ([_, k3, k4], token, leaves) = o.sessions().await;
    let proof = |max: u128, leaf| CallProof {
        maxValue: U256::from(max),
        proof: vec![leaf],
    };
    let (refund, to_token) = (proof(CLAIMED, leaves[1]), proof(0, leaves[0]));
    let transfer = transferCall::new((o.relayer_address, U256::ONE)).abi_encode();
    let r = U256::from(CLAIMED / 100);
    let below = |calls, k, proofs| Batch(calls, U256::ZERO, vec![k], Some(proofs));
    let repay = below(vec![o.repay(r)], &k3, vec![refund.clone()]);
    let session = || {
        let calls = vec![call(token, U256::ZERO, transfer.clone()), o.repay(r)];
        below(calls, &k4, vec![to_token.clone(), refund.clone()])
    };
    let (qr, qs) = (
        o.quote_with(&o.config(), &repay).await,
        o.quote_with(&o.config(), &session()).await,
    );
    let tight = Config {
        repay_gas_limit: qr.gas_limit - 1,
        ..o.config()
    };
    let over = o.try_quote(&tight, &repay).await;
    let capped =
        matches!(over, Err(Refusal::GasLimitTooHigh { max }) if max == qr.gas_limit - 1);
    assert!(capped, "{over:?}");
    let config = Config {
        per_node: format!("{}/1h", qr.gas_limit + qs.gas_limit)
            .parse()
            .unwrap(),
        session_gas_limit: qs.gas_limit,
        repay_gas_limit: qr.gas_limit,
        ..o.config()
    };
    let path = db("debt");
    let rel = Relayer::start(o.relayer.clone(), config, &path)
        .await
        .unwrap();
    let debt = U256::from(CLAIMED / 1000);
    owe(&path, o.identity(), debt);
    let draft = async |b: &Batch<'_>| Draft {
        wallet: o.wallet,
        create: None,
        data: o.authorize(b, None).await,
    };
    let owed = rel.quote(&draft(&session()).await).await;
    assert!(
        matches!(owed, Err(Refusal::DebtOwed { debt: d }) if d == debt),
        "{owed:?}"
    );
    let quoted = rel.quote(&draft(&repay).await).await.unwrap();
    assert_eq!((quoted.debt, quoted.surcharge), (debt, U256::ZERO));
    let relay = async |b: &Batch<'_>, q: &Quote| {
        let data = o.authorize(b, Some(&q.call_gas)).await;
        rel.relay(&o.request_at(&data, q.gas_limit).await).await
    };
    let over = Quote {
        gas_limit: qs.gas_limit + 1,
        ..qs.clone()
    };
    let high = relay(&session(), &over).await;
    let capped =
        matches!(high, Err(Refusal::GasLimitTooHigh { max }) if max == qs.gas_limit);
    assert!(capped, "{high:?}");
    let owed = relay(&session(), &qs).await;
    assert!(
        matches!(owed, Err(Refusal::DebtOwed { debt: d }) if d == debt),
        "{owed:?}"
    );
    // Past its row's lag, the identity sends its next batch.
    let landed = async |id| {
        o.settle(&rel, id, included).await;
        let lag = o.config().receipt_lag_blocks;
        o.owner.anvil_mine(Some(lag), None).await.unwrap();
        rel.tick().await.unwrap();
    };
    landed(relay(&repay, &qr).await.unwrap()).await;
    assert_eq!(rel.debt().unwrap(), U256::ZERO, "the repay left a debt");
    landed(relay(&session(), &qs).await.unwrap()).await;
    let full = relay(&session(), &qs).await;
    let Err(Refusal::WindowFull { until }) = full else {
        panic!("{full:?}")
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap().as_secs();
    assert!(until > now && until % 3600 == 0, "{until}");
}
