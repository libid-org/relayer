# libID relayer

Sends signed `AUTHORIZED_MODE` batches of libID factory wallets, starting with
one-transaction onboarding through `WalletFactory.createAndExecute`. EIP-7702
accounts are refused as `UnknownWallet`. One relayer serves one chain with one
key.

The relayer pays a batch's gas first and is repaid inside the batch. Every
batch, a first sign-in too, carries a refund that covers its whole cost, and is
refused without it. The relayer can still lose when a batch that passed its
check fails on chain: its gas when it reverts, its gas and the value it was
fronted when its refund is skipped. Each genesis identity repays its own losses
before another batch of it is taken.

## Run

```sh
relayer --config relayer.toml run     # check the chain, then serve
relayer --config relayer.toml stats   # what the ledger holds now
relayer --config relayer.toml stats --json
```

`--config` defaults to `RELAYER_CONFIG`, then `relayer.toml`. `run` stops on
Ctrl-C or SIGTERM once requests in flight finish; a second signal exits at
once. `stats` opens the ledger read-only and prints its rows by status, the
losses not yet charged, the identities' debt, and what the relayer's sends
spent and their refunds repaid. It holds the database for milliseconds beside a
running relayer, whose writes wait up to 5 s for it.

## Ledger

`[state] db` is a SQLite file with one row per genesis identity
(`platformId`, `idNode`): `create`'s, or the wallet's `genesisIdentity()` for
an existing wallet, whatever its salt. The row holds the identity's request,
its signed send and cancels, written before each broadcast, then what its
receipt spent and repaid. A request's second step has a row of its own beside
it. A charged row is dropped `receipt_lag_blocks` after its receipt, so a
reorg that removes it has it sent again and charged anew; a failed one an hour
after it failed. A batch's row stays to be read as long as its second step's,
without holding its identity.

- An identity has one request in flight: another is `IdentityBusy` until the
  row is dropped or failed, and its second step's too, unless that was put
  off: the next request replaces it. Before its check, a
  relay answers only for its own id; busy answers after it, so a batch the
  wallet's key did not sign is refused by its check and learns nothing of the
  identity's request.
- Each charge is booked, in the transaction that stores it, in a one-row
  ledger and in the identity's debt. The ledger's `spent` adds the send's gas
  and L1 fee, plus its value when its refund was skipped; its `repaid` adds
  `R - value` when the key's balance, from the block the send was pinned at to
  its receipt's block, shows the refund landed, so it counts the surplus of
  every landed batch. One send is in flight per key, so that rise is the
  batch's; a transfer to the key from anyone else in that span counts as its
  refund too, and its sender has paid the debt. A send that reverted, or was
  cancelled, because a copy of its batch landed first is refunded too, and
  adds R: its send fronted no value. A loss, what was spent beyond what was
  repaid, adds to the identity's debt; a landed refund clears the debt it was
  admitted to repay. A cancel with no refund in that span, the relayer's own
  send priced out of its window, adds to `spent` alone: the relayer's loss,
  which the surcharge spreads, also when its balances stay unread
  `receipt_lag_blocks` after they first failed to read. So does a send's
  charge the relayer cannot attribute, its balances unread that long or its
  receipt unparsed, which also clears the debt its batch was admitted to
  repay: the doubt goes to the identity. A charge a reorg replaces is
  subtracted first, from the debt, the ledger, and whether the identity
  repaid or failed a repay.
- Quoted or relayed, an identity with a debt is `DebtOwed` (`args.debt`) for
  any batch but a repay: a session batch of refund calls only, at most
  `repay_gas_limit` (`/v1/config`'s `repayGasLimit`), or a sign-in, an
  onboarding or a login of an existing wallet. An identity with no live
  session repays with a sign-in; on chain 1, where onboarding is
  closed, with a login. Its refund must cover its gas, the debt and the
  surcharge, or it is `RefundTooLow`. A repay that runs without repaying,
  reverted or its refund skipped with no refund since its send was pinned,
  is the identity's last batch: `RepayFailed`. A cancel, a charge the
  relayer cannot attribute, or a failure before broadcast, does not.
- While the ledger's `spent` is above its `repaid`, quotes and checks add a
  surcharge of `fee_percent` of the price.
- Under `min_balance` sending pauses until the key is funded.
- A database of another schema version is refused, naming the fix: start on
  a fresh file. This is a pre-release; there is no migration. Before moving
  to a fresh file, stop sending and wait until the old binary's `stats`
  shows no request queued or sent: a fresh ledger forgets them, and a send
  of theirs mined after its start pauses sending as a foreign nonce.

## Configure

[`relayer.example.toml`](relayer.example.toml) lists every key, with what it
means. Durations are humantime (`"10s"`); wei amounts are decimal strings.
Relative paths are read from the file's directory. Loading refuses, naming the
setting, an empty `supported_releases`, a zero `block_time`, `poll_interval`,
`request_timeout`, `tick_timeout` or `concurrency_limit`, an
`inclusion_window`, `quote_validity`, `queue_wait`, `loss_hold` or
`max_root_delay` not in whole seconds, a `tip_percentile` outside 50 to 90, an
`inclusion_window` under two `block_time`s, a `max_cancel_fee_percent` under 1.1 × `max_fee_percent`, a
`max_gas_limit` above 2^24 (EIP-7825), an `l1_margin_percent` under
100, a `receipt_lag_blocks` or `node_error_ticks` of 0, a fixed `fee_params`
with a `denominator` or `elasticity` of 0, a `session_gas_limit`
or `repay_gas_limit` of 0 or
over `max_gas_limit` or `per_node_gas`'s smallest window, a `login_gas` of 0, a
`max_gas_limit` over `per_ip_gas`'s, `per_ip_gas` without `per_ip`, `relay_onboarding = true` on
chain 1, an API port equal to `metrics_port`, and an empty `RELAYER_RPC_URL`,
`[chain] rpc_url`, `RELAYER_SIGNER` or `[key] signer`.

A tick, and each node request, ends at `tick_timeout`: a tick past it is dropped
and logged, and the next resumes its sends, which are committed before they are
broadcast.

The environment overrides the file:

| Variable          | Overrides          |
| ----------------- | ------------------ |
| `RELAYER_CONFIG`  | `--config`         |
| `RELAYER_RPC_URL` | `[chain] rpc_url`  |
| `RELAYER_SIGNER`  | `[key] signer`     |
| `RELAYER_PORT`    | `[http] port`      |
| `RUST_LOG`        | the log filter, `info` by default |

The signer is a 64-hex-digit key or an AWS KMS key id, alias or ARN
(`alias/libid-relayer`), with credentials from the AWS environment. Prefer
the environment for both the key and an RPC URL with an API key. Logs show
the RPC URL's scheme, host and port only.

## Startup checks

`run` refuses to start, naming the fix, on what waiting does not cure:

- the node's chain id differs from `[chain] chain_id`, or a `network_file`'s;
- on an OP-stack chain, or with `fee_params = "header"`, `block_time` is more
  than 25% off the chain's mean block time over the last 10 seconds of blocks;
- the node does not serve `eth_simulateV1` of two calls in one block at a set
  time, as every request runs it;
- the signer's address differs from `[key] address` (a KMS key included);
- the factory has no code;
- the factory has published no release;
- the latest release's `FACTORY()` and `REGISTRY()` are not the factory's;
- the release's EntryPoint v0.9 has no code;
- the OP-stack operator fee cannot be read;
- another relayer holds the ledger's lock (`<db>.lock`);
- the chain's nonce of the key disagrees with the ledger's.

It logs a warning, naming the fix, and serves through what the running relayer
serves through:

- the latest release is not in `supported_releases`: its new wallets are
  `UnsupportedRelease`;
- the signer's balance is under `min_balance`: sending pauses until it is
  funded;
- the OP-stack operator fee is on, which pauses sending while a tick finds it
  on, or `L1Block` has no operator fee getters.

## HTTP API

On `[http] port`:

| Route                  | Body                     | Answer |
| ---------------------- | ------------------------ | ------ |
| `GET /v1/config`       |                          | `200` chain id, relayer (the refund address), factory, registry, supported releases, limits (`maxGasLimit`, `sessionGasLimit`, `repayGasLimit`, `loginGas`, `maxRootDelaySeconds`, …), `feePercent` |
| `POST /v1/quote`       | `{wallet, create?, data}` | `200 {relayer, callGas, gasLimit, rootGasLimit, maxFeePerGas, l1FeeBound, minRefund, surcharge, debt, validUntil}` |
| `POST /v1/relay`       | `{wallet, create?, data, gasLimit}` | `202 {id, status}` |
| `GET /v1/relay/{id}`   |                          | `200 {status, txHashes, blockNumber?, reverted?, error?, root}` |
| `GET /health`          |                          | `200 OK`, or `503` once no tick succeeded for `tick_timeout` and ten poll intervals |

The API answers CORS preflights from any origin, for `GET` and `POST` with a
`content-type` header; it takes no credentials.

The relayer sends a batch that signs its wallet in, which takes a fresh
identity proof: a top-level call of the wallet (itself or `address(0)`) to
`addSessionByLogin`, or to `linkIdentity` while the wallet has no code or never
had a session, as a new wallet's onboarding does. With
`relay_onboarding = false`, as on chain 1 always, a wallet that never had a
session, with code or without, is `OnboardingClosed`: its first transaction
comes from an account with ETH, or the person signs in on another network. The
relayer also sends a session batch: one of an existing factory wallet whose
every signature is by a session live at the batch's `at`, at most 16 sessions.
Anything else is `SignInMissing`, quoted or relayed. The refund calls
`(relayer, R, "")` may stand anywhere in a batch and are summed.

A batch's gas limit is at most `session_gas_limit` and `login_gas` for each
login (`/v1/config`'s `sessionGasLimit` and `loginGas`), up to `max_gas_limit`.
A login is a top-level call to a login function of its own wallet or another of
the factory's, such as `linkIdentity` or `removeSessionsByLogin`. Room is for as
many logins as the wallet's own threshold, read from the chain, 1 before the
wallet exists, and one more, for a link or a removal beside a sign-in; more
logins get no more gas. Creating the wallet counts as one login more. With the
example's limits, a new device signs in at any threshold up to 4, one login a
platform. A batch of over 15 calls is priced at twice its gas or so (see
`callGas` below), so most sign-ins that long are `GasLimitTooHigh`.

With the default limits, the most gas a sign-in can cost the relayer, when it
fails on chain after its check, is:

| Sign-in | Gas | With a link |
| ------- | --- | ----------- |
| first, creating the wallet | 5M | 7M |
| at a threshold of 1, 2, 3, 4 | 3M, 5M, 7M, 9M | 5M, 7M, 9M, 11M |

A first sign-in on a real GitHub proof, with a bind, a claim, a 250k swap and
the refund, is quoted 3.22M. Each login spends a fresh real proof, a sign-in's
each of another account, and the threshold is on chain, raised only by as many
platforms' admins. A proven identity can leave two such batches unpaid: the
first loss is its debt, and the second, lost while repaying it, is
`RepayFailed` from then on.

A below-quorum draft's dummy signature stops its run before the
session rules' check, so a quote adds that check's gas for a draft that carries
call proofs: `WalletGas::rules` from libid-contracts' wallet gas snapshot, a native
refund's and each further call's, which a deeper scope proof or a larger call
exceeds.

A quote's `minRefund` is the gas price; the client signs a refund of at least
`value + minRefund + surcharge + debt`, `debt` its identity's, and a send's fee
cap comes from the refund less the surcharge and the debt.

A batch that queues one root operation of its own wallet (`queueRoot`), whose root
delay is at most `max_root_delay` (`/v1/config`'s `maxRootDelaySeconds`), gets a second
step: once the operation is ready, the relayer sends the wallet's `executeRoot` for it,
once, at a gas limit of 150,000 (the quote's `rootGasLimit`, 0 without a second step).
`minRefund` and `l1FeeBound` cover both steps, and a relay needs a refund for both. The
status' `root` is null without a second step. Else its `status` is `waiting` until the
batch lands, then the step's own, as a request's, beside its `txHashes`; `skipped` when
the batch brought none: it failed, was cancelled or reverted, or did not repay. A step
is `failed` when it is not sent: the operation is gone, executed or cancelled by
someone else (`RootOperationUnknown`), reverts, or takes more gas. What may pass puts it
off, still `queued`: a base fee over what the refund kept, an operation not ready after
all, or a node error. It is then tried every 15 seconds, after the batches in the queue,
for up to 10 minutes after the operation is ready. One that an outage or a pause held for
longer is still tried once. The refund keeps the step's worst cost whatever becomes of
it, so a step leaves no debt. With a longer delay, or several operations in one batch,
their owner has each executed another way.

A step that was put off does not hold its identity: `receipt_lag_blocks` after its batch
landed, the identity's next request replaces it, such as one that cancels the operation.
The step is then never sent, its batch's id is `UnknownRequest`, and an operation that is
not cancelled stays queued in the wallet, for anyone to execute.

Session batches count their gas in their identity's windows, `per_node_gas`:
over a full one a relay is `WindowFull` until it ends (`args.until`). A batch with a
login does not: each login takes a fresh proof, which the wallet registry spends. With
`per_ip = true`, every relay names its client in its rightmost
`X-Forwarded-For` entry, an IPv6 address keyed at its /48, or is refused as
`BadRequest`; every batch counts in its client's windows, `per_ip_gas`, and
one that does not repay holds its client for `loss_hold` from when it is first
charged, a reorg that lands it again unpaid keeping that end and one that
re-books it paid releasing it, refusing identities that never repaid a batch
as `ClientHeld` (`args.until`, the latest end of the client's holds). Off, no
header is read and nothing is held per IP. A request that fails before its
send takes its gas back out of the windows it counted in, so checking it again
counts it once.

A login in the wallet's
own batch names the wallet as its submitter. A login at the head of the
batch can sign that batch: a new device's key alone, or two platforms'
logins at 2 of 3. A login after any other call signs only from the next
second. Below quorum a call of the wallet itself is an admin operation,
which the wallet refuses, so a new device signs in with its login at the
head of its batch. A below-quorum session batch is relayed.
`removeSessionsByLogin` does not count: it adds a session only when its
payload carries a key.

`create` is `{platformId, idNode, salt}` when the batch creates the wallet.
`data` is `execute(AUTHORIZED_MODE, data)`'s data; a quote's carries dummy
signatures and a zero `callGas` floor per call. A quote's `callGas` is an
array, one floor per call, the least gas the wallet gives that call: what it
used and a quarter, measured on cuts of the draft (its first `k` calls) run
four a block, for batches of up to 15 calls, at most the whole run's gas; a
longer batch, or one whose cuts do not run, gets the whole run's gas for
each. Of a cut billed at its EIP-7623 calldata floor, the call after it is
measured from its calldata alone. The gas limit is
the most of the run at its margin and, before each call, the gas its cut
used with the calldata of the calls it leaves out, times `(64/63)^(d−1)` for
the outer frames' kept 1/64, at that margin, plus
`(floor + CALL_OVERHEAD) × (64/63)^d`, `d` 4 on the create path and 2
otherwise; without cuts, the run plus that of the highest floor. A relay
measures the signed batch the same way. A call that needs more than its run
showed, made dearer by an earlier call or swallowing a failure deep down, may
be starved by whoever sends the signed batch.

A status is `queued`, `sent`, `included`, `cancelled` or `failed`;
once its row is dropped (see [Ledger](#ledger)) the request is
`404 UnknownRequest`. Relaying the same request again answers its current
status; a failed one is checked and queued again. A later request of the same
identity replaces a failed one, or one whose second step failed or was put off, and
the replaced id is then `UnknownRequest`.

A batch whose signed transaction would be over 128 KiB, which node
pools refuse, is `TooLarge`; `/v1/config` gives that bound as
`maxTransactionBytes`. A first send the node's pool refuses, naming in whole
words a replacement, an underpriced or oversized transaction, a full pool
(`is full`), `fee`, `gas` or `funds`, is uncommitted: refused for good (`fee`,
`gas`, `funds`, `oversized`, with no `replacement`, `underpriced` or `compete`)
it fails its request as `Node`; refused for now it holds the
queue and fails as `Node` after `node_error_ticks` ticks in a row; refused
because a pending transaction of the key holds its nonce it pauses sending.
Any other error, `nonce too low` and a rate limit included, keeps the send
committed: it is watched, sent again and cancelled at its window's end like
any other.

A receipt that does not parse for `node_error_ticks` ticks in a row, ticks
before its nonce is mined included, is charged, once that nonce is mined, to
the relayer at the most its send or a cancel costs in gas and L1 fee, without
the value the send fronts, which a landed send to a vouched wallet cannot lose
and a cancel never sends, and its request fails as `Node`; until then the send
is watched, sent again and cancelled as usual.

A batch's deadline must cover the inclusion window and be at most `max`:
the latest block's time plus `inclusion_window`, `quote_validity`,
`queue_wait` and two `block_time`s, which `validUntil` plus
`queueWaitSeconds` and the window stays within. A later one is
`DeadlineTooFar` (`args.max`). A queued request is sent while its deadline
covers the window. A send is sent again until its window ends, never past
its deadline: a send in flight at a restart, or one a reorg removed, has
one window from when it is first watched again. One the node no longer
holds is run again first, and cancelled at once when its run reverts or the
node refuses it for good, as for a first send.

A refusal is `{"error": {"name", "message", "args"?, "contract"?}}`:

| Status | Names |
| ------ | ----- |
| `400`  | `BadRequest`, `NoncanonicalData`, `RefundMissing`, `SignInMissing`, `OnboardingClosed`, `RefundTooLow`, `GasLimitTooLow`, `GasLimitTooHigh`, `TooLarge`, `ValueTooHigh`, `UnknownWallet`, `UnsupportedRelease`, `Expired`, `DeadlineTooFar`, a reverting batch's decoded error (`Reverted` when unknown) |
| `402`  | `DebtOwed`: repay `args.debt` first, with a batch of refund calls only or a sign-in |
| `403`  | `RepayFailed`: a repay of the identity failed; its batches are not taken again |
| `404`  | `UnknownRequest` |
| `408`  | past `request_timeout` |
| `409`  | `IdentityBusy`: another request of the identity is in flight, `args.id` |
| `429`  | `WindowFull`, `ClientHeld`: until `args.until`, in unix seconds |
| `503`  | `RelayerUnderfunded`, `Paused`, `Node`, `Ledger` |

`GET /metrics` is OpenMetrics on `[http] metrics_port`, under `libid_relayer_`;
`debt_wei` is the identities' losses not yet repaid.

## Local stack

```sh
docker compose up --wait --build   # anvil, the wallet stack, the relayer
cargo test --test e2e -- --ignored --nocapture
docker compose down -v
```

The API is on `127.0.0.1:8080`, metrics on `:9090`, anvil on `:8545`. The
`deploy` one-shot (`examples/deploy_local.rs`) deploys the contracts' test
stack, whose verifiers, X's, GitHub's and Telegram's, check no proof, and
writes the relayer's file. The relayer signs with anvil's dev key #1, a public
key: never fund it on a real chain. Run `down -v` before starting again: a
ledger on a fresh anvil fails the nonce check. Anvil mines only on
transactions, so a paid row there stays until `receipt_lag_blocks` more blocks
are mined. Beside `relayer.toml`, the one-shot writes `stack.json`, the
addresses a page passes the client: the wallet registry's, the identity
registry's and the escrow's.

## Client

`@libid/relayer-client`, in the libID monorepo (`ts/packages/relayer-client`),
connects a user through the API with one login: it makes their wallet or adds a
key to it, links their handle, claims what the escrow holds for it, swaps a
token when the claimed ETH falls short, and repays the relayer, in one relayed
transaction. It also relays a limited session's batches, repaid by its refund
leaf. [`ts/`](ts/README.md) holds its e2e tests against this repo's compose
stack.

## Operate

- Point `rpc_url` at one node, or at a gateway that sends and reads through
  the same one. The relayer reads the key's nonce, receipts and balances across
  calls and trusts each answer; a gateway that spreads calls over nodes that
  disagree is not supported. It reads the key's balance at the block a
  request's first send was signed at and at its receipt's, until both read,
  so the node keeps state from that block on: past the send's window, its
  cancel's inclusion, slow ticks and any downtime. An archive node does; one
  that prunes state sooner may not.
- Put a proxy in front of the relayer (Cloudflare, an AWS load balancer)
  that buffers whole request headers and bodies, closes idle connections,
  and limits connections and requests per IP. The relayer sets no header
  deadline and no connection limit of its own: half-sent headers or bodies
  sent to it directly hold its file descriptors and its quote and relay
  permits. Config, status and `/health` answer outside those permits; a
  shutdown waits for requests in flight at most `request_timeout`. The
  relayer bounds losses per identity, and per IP only with `per_ip`, which
  trusts the rightmost `X-Forwarded-For`: only behind a proxy that appends
  it.
- Keep `/metrics` private: it has its own port for that.
- Watch `libid_relayer_oldest_in_flight_seconds`: a node that refuses sends
  and cancels with errors that name no pool refusal stalls the queue with no
  tick failing. A second step that waits raises it too, for up to 10 minutes.
- Run one instance per key. The ledger's lock stops a second one on the same
  file, not on another host.
- Fund the key. Under `min_balance` the relayer pauses sending and answers
  `503`; watch `libid_relayer_key_balance_wei` and `libid_relayer_paused`.
- Watch `libid_relayer_debt_wei`: losses identities have not repaid. While
  the ledger's spent is above its repaid, quotes carry the `fee_percent`
  surcharge.
- While sending is paused, for any reason, a relay answers `503 Paused`.
  Sending resumes on its own once the key is funded, the operator fee is off,
  a lagging node serves our missing receipt, or the key's nonce is mined up to
  the ledger's. A nonce behind the ledger's with none of our sends in flight
  also fails each tick, so `/health` answers `503`. Another sender's transaction
  on the key, pending at our nonce or mined, holds the pause until a restart,
  and start refuses while the key's nonce is past the ledger's: inspect the
  key, then start on a fresh `db`, which drops the identities' debts and the
  ledger.
- Every refund pays the sending key, which `/v1/config` serves as `relayer`.
  Do not rotate it: agent sessions scope their refund leaf to that address,
  and a new key breaks every one of them.
- For a KMS key, set `RELAYER_SIGNER=alias/<name>` and `[key] address` to the
  key's address.

The image (`Dockerfile`) reads `/etc/relayer/relayer.toml` and holds no key.
Point `[state] db` at a mounted volume, such as `/var/lib/relayer/relayer.db`.
Give the container a stop grace period over `request_timeout`, such as
compose's `stop_grace_period`: Docker's default of 10 s kills the relayer
before requests in flight finish.

## Known gaps

- A reorg deeper than `receipt_lag_blocks` that removes a paid send after its
  row is dropped, or one that removes a send charged at its worst, leaves the
  key's nonce behind the ledger with nothing to send again: sending pauses,
  ticks fail and `/health` answers `503` until that nonce is mined, and start
  refuses with nonce drift.
- A send whose L1 fee rises past its margined bound costs more than its
  refund covers: a repay's debt repayment absorbs the excess, so the ledger
  stays right but that identity's debt is understated.
- A reorg that removes the block a send was pinned at leaves its refund
  unread: its charge is the relayer's, unattributed, `receipt_lag_blocks`
  after that read first fails. One that mines a send in one block with the
  key's next counts both sends' costs and refunds in the first one's charge: a
  paid send whose next one reverts there is charged to its identity as unpaid.
- A batch that someone else copies from the public mempool and lands first
  makes the relayer's own send revert, so it brings no second step: `root` is
  `skipped`, and the operation, which the refund paid for, stays queued in the
  wallet.
- A second step still pending as its inclusion window ends is cancelled, not
  sent again: a second try could cost more than the refund kept for one.
- A reorg that removes a batch and its second step, both lost by the node, has
  the step cancelled, as it does not run until the batch lands again: the
  operation stays queued in the wallet.
- A reorg that moves a charged send to another block keeps the charge of its
  first block: a batch that reverts in its new block stays booked as
  refunded.
- A send that lands with the OP-stack operator fee on, after a tick found it
  off, pays that fee too, which its charge leaves out: its refund reads short
  by the fee, and the send is charged to its identity as unpaid.
- On an OP-stack chain, a receipt the node serves without `l1Fee` is read as
  an L1 fee of 0: its refund reads short by the real L1 fee, and the send is
  charged to its identity as unpaid.
- A send whose pinned block the node no longer holds state for when its
  balances are read, its cancel slow to land or the relayer down longer than
  the node keeps state, is charged to the relayer, unattributed,
  `receipt_lag_blocks` after that read first fails, which clears the debt its
  batch was admitted to repay.
- A first send the pool refuses is undone when the node then has no such
  hash. Behind a gateway that sends it to several nodes and answers one's
  refusal, another may hold it: it mines anyway, the key's nonce passes the
  ledger's, sending pauses and start refuses with nonce drift.

## Build

The contract bindings come from the `libid-contracts` crate, a git dependency
pinned to a commit of [libID-contracts](https://github.com/libid-org/libID-contracts)
in `Cargo.toml`. The crate embeds forge artifacts that its repo does not
commit, so vendor them into cargo's checkouts once per pin, before any other
cargo command:

```sh
scripts/vendor-contracts.sh          # builds them there: needs forge, jq, curl
scripts/vendor-contracts.sh <clone>  # or copies them from a libID-contracts
                                     # clone at a pinned commit that ran
                                     # its scripts/vendor-artifacts.sh
```

Moving a pin: change its `rev` in `Cargo.toml`, then run the script again. The
Docker build runs the script itself.

Three pins name commits, not releases. Each moves when the web wallet contracts
are released:

| Pin | Used by | At the release |
| --- | ------- | -------------- |
| `libid-contracts` in `[workspace.dependencies]` | the relayer and its tests | moves to the released contracts, with the relayer's own changes for them |
| `stack-contracts` in `[dev-dependencies]` | the local stack, and `@libid/contracts` in `ts/` | goes: the stack uses the pin above again |
| `LIBID_REV` in `scripts/vendor-relayer-client.sh` | the client that `ts/` tests | moves to libID's main, or gives way to the published package |

The stack's contracts are ahead of the relayer's because the client needs them:
a login adds a session, and a link carries no key. The relayer runs unchanged on
them for the client's batches; it does not count a link on them as a login.

## Test

```sh
cargo test
```

The tests start their own `anvil` (Foundry), which must be on `PATH`.
`tests/e2e.rs` needs the local stack and is ignored by `cargo test`: run it with
`cargo test --test e2e -- --ignored`. Without the stack it skips, and under CI
it fails.

CI (`.github/workflows/ci.yml`) runs the vendor script, then formatting,
clippy and the tests, on the Foundry and Rust versions it pins; its `e2e` job
runs the client's unit tests at the pinned libID commit, then the Rust and the
client's e2e tests against the compose stack; its `swap-fork` job runs the
client's swap routes on a fork of Base's live head (`pnpm -C ts test:fork`), the
only job given `BASE_RPC_URL`, and is not meant to be required. CI fetches every
pin from GitHub, so it fails while a pinned commit is not pushed there.
