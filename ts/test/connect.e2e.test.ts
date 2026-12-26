/// `connect` through the compose stack (README, "Local stack"): one login makes a
/// user's wallet or adds a key to it, links their handle, claims what waits for it
/// and repays the relayer, in ETH or by a swap through a mock of Uniswap's router.
/// Skips without the stack; fails under CI.

import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  AUTHORIZED_MODE,
  authorizedData,
  calls,
  ceremonyProofVerifierAbi,
  DIRECT_NONCE_KEY,
  executeDigest,
  handleEscrowAbi,
  identityRegistryAbi,
  LINK_IDENTITY_DOMAIN,
  OPERATIONS_DOMAIN,
  platformId,
  policyHashOf,
  type SessionPolicy,
  walletRegistryAbi,
  walletTransactionData,
  webWalletAbi,
} from '@libid/contracts'
import {
  type Abi,
  type Address,
  createPublicClient,
  createTestClient,
  createWalletClient,
  encodeAbiParameters,
  erc20Abi,
  type Hex,
  http,
  isAddressEqual,
  keccak256,
  parseAbi,
  parseAbiParameters,
  parseEther,
  parseGwei,
  zeroHash,
} from 'viem'
import { generatePrivateKey, privateKeyToAccount } from 'viem/accounts'
import { foundry } from 'viem/chains'
import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'vitest'

import {
  agentPolicy,
  type Connect,
  connect,
  connectTransactionData,
  encodeExecutions,
  MoreSignersNeeded,
  NATIVE_TOKEN,
  type Replacement,
  relayerConfig,
  relaySession,
  replacementWallet,
  waitFor,
  walletFor,
  WalletUnconfirmed,
} from '@libid/relayer-client'

const API = 'http://127.0.0.1:8080'
const ANVIL = 'http://127.0.0.1:8545'
const repo = join(import.meta.dirname, '..', '..')
const [X, GITHUB, TELEGRAM] = ['x', 'github', 'telegram'].map(platformId)
const ONE = parseEther('1')

const admin: SessionPolicy = {
  validAfter: 0,
  validUntil: 0,
  admin: true,
  signers: 0,
  rules: { scopeRoot: zeroHash, domainsRoot: zeroHash, paymastersRoot: zeroHash, allowances: [] },
}

const client = createPublicClient({ chain: foundry, transport: http(ANVIL), pollingInterval: 200 })
const anvil = createTestClient({ mode: 'anvil', transport: http(ANVIL) })

async function stack() {
  const json = execFileSync(
    'docker',
    ['compose', 'exec', '-T', 'relayer', 'cat', '/etc/relayer/stack.json'],
    { cwd: repo, encoding: 'utf8' },
  )
  const page = JSON.parse(json) as Pick<Connect, 'registry' | 'identityRegistry' | 'escrow'>
  const config = await relayerConfig(API)
  const [, , anyone] = await createWalletClient({ transport: http(ANVIL) }).getAddresses()
  const sender = createWalletClient({ account: anyone, transport: http(ANVIL), chain: foundry })
  const read = { address: page.registry, abi: walletRegistryAbi } as const
  const verifiers = await client.readContract({ ...read, functionName: 'proofVerifier' })
  const stub = (platform: Hex) =>
    client.readContract({
      address: verifiers,
      abi: ceremonyProofVerifierAbi,
      functionName: 'verifierOf',
      args: [platform, 1],
    })
  const native = await client.readContract({
    address: page.escrow,
    abi: handleEscrowAbi,
    functionName: 'NATIVE',
  })
  return {
    page: { relayerUrl: API, client, ...page },
    config,
    sender,
    native,
    stubs: { [X]: await stub(X), [GITHUB]: await stub(GITHUB), [TELEGRAM]: await stub(TELEGRAM) },
  }
}
let s: Awaited<ReturnType<typeof stack>>

const mined = async (hash: Hex) => {
  const receipt = await client.waitForTransactionReceipt({ hash })
  expect(receipt.status).toBe('success')
  return receipt
}
type Call = { to: Address; value?: bigint; data?: Hex }
const send = async (call: Call) => mined(await s.sender.sendTransaction(call))
/// A block whose time is that many seconds later: anvil's own may share a second.
const later = (seconds: number) => anvil.mine({ blocks: 1, interval: seconds })
const balance = (address: Address) => client.getBalance({ address })

/// An account of a platform: the nodes its logins name.
type Person = Pick<Connect, 'idNode' | 'handleNode'> & { platform: Hex }
const person = (platform = X): Person => ({
  platform,
  idNode: generatePrivateKey(),
  handleNode: generatePrivateKey(),
})
const identityOf = (platform: Hex, idNode: Hex) =>
  keccak256(encodeAbiParameters(parseAbiParameters('bytes32, bytes32'), [platform, idNode]))
const deposit = async (p: Person, token: Address, amount: bigint) => {
  const value = token === s.native ? amount : 0n
  const args = [p.platform, p.handleNode, token, amount] as const
  await send(calls.handleEscrow.deposit(s.page.escrow, value, ...args))
}
const waiting = (p: Person, token = s.native) =>
  client.readContract({
    address: s.page.escrow,
    abi: handleEscrowAbi,
    functionName: 'escrowed',
    args: [p.handleNode, token],
  })
const handleOf = async (p: Person) => {
  const read = { address: s.page.identityRegistry, abi: identityRegistryAbi } as const
  return (
    await client.readContract({ ...read, functionName: 'handleBinding', args: [p.handleNode] })
  )[0]
}
const sessionOf = (wallet: Address, key: Hex) =>
  client.readContract({
    address: wallet,
    abi: webWalletAbi,
    functionName: 'sessionOf',
    args: [key],
  })

const stubAbi = parseAbi([
  'function setNodes(bytes32 idNode, bytes32 handleNode)',
  'function setObservedAt(uint64 t)',
])
const STUB_PAYLOAD = parseAbiParameters(
  '(uint16 ceremonyVersion, bytes32 operationDomain, bytes32 authorizationNonce, bytes transactionData)',
)
/// Has the platform's stub, which checks no proof, report the person at that time.
async function report(p: Person, observedAt: bigint) {
  const stub = { address: s.stubs[p.platform], abi: stubAbi } as const
  const args = [p.idNode, p.handleNode] as const
  await mined(await s.sender.writeContract({ ...stub, functionName: 'setNodes', args }))
  await mined(
    await s.sender.writeContract({ ...stub, functionName: 'setObservedAt', args: [observedAt] }),
  )
}
/// A proof of the person over `transactionData`, later than any before it.
async function prove(p: Person, operationDomain: Hex, transactionData: Hex) {
  await later(1)
  const { timestamp: observedAt } = await client.getBlock()
  await report(p, observedAt)
  const authorizationNonce = generatePrivateKey()
  const claim = { ceremonyVersion: 1, operationDomain, authorizationNonce, transactionData }
  const payload = encodeAbiParameters(STUB_PAYLOAD, [claim])
  return { observedAt, proof: { platformId: p.platform, verifierVersion: 1, payload } }
}
/// A login of the person with a new key, as a page's ceremony returns it.
async function login(p: Person, replacement?: Replacement) {
  const k = privateKeyToAccount(generatePrivateKey())
  const { registry } = s.page
  const { chainId } = s.config
  const commits = { chainId, registry, key: k.address, policy: admin, replacement }
  const { proof, observedAt } = await prove(p, OPERATIONS_DOMAIN, connectTransactionData(commits))
  return {
    proof,
    observedAt,
    expiresAt: Number(observedAt) + 3600,
    idNode: p.idNode,
    handleNode: p.handleNode,
    signer: { key: k.address, sign: (hash: Hex) => k.sign({ hash }) },
    policy: admin,
  }
}
type Login = Awaited<ReturnType<typeof login>>
type Options = Pick<Connect, 'wallet' | 'replacement' | 'session' | 'routes'>

/// `f`, again while the identity's last request holds it: its row is dropped
/// `receipt_lag_blocks` blocks after its receipt, and anvil mines only on demand.
async function whenFree<T>(f: () => Promise<T>): Promise<T> {
  for (let tries = 1; ; tries++) {
    try {
      return await f()
    } catch (e) {
      if ((e as Error).name !== 'IdentityBusy' || tries === 60) throw e
      await anvil.mine({ blocks: 1 })
      await new Promise((r) => setTimeout(r, 300))
    }
  }
}
/// Connects by the logins as a page does. Each new key has a session, the relayer
/// is no poorer, and the wallet holds what the batch leaves it.
async function connected([first, ...more]: Login[], o: Options = {}) {
  const held = await balance(s.config.relayer)
  const done = await whenFree(() => connect({ ...s.page, ...first, more, ...o }))
  const landed = await waitFor(API, done.id, { timeoutMs: 60_000, client, connected: done })
  for (const { proof, idNode, signer } of [first, ...more]) {
    const identity = identityOf(proof.platformId, idNode)
    expect(await sessionOf(done.wallet, signer.key)).toMatchObject({ identity, admin: true })
  }
  expect(await balance(s.config.relayer)).toBeGreaterThanOrEqual(held)
  const cost = done.loginFee + done.gasRefund + done.surcharge + done.debt
  return { ...done, ...landed, cost, signer: first.signer }
}
/// A person with a wallet, made from the ETH that waited for their handle.
async function settled() {
  const p = person()
  await deposit(p, s.native, ONE)
  return { p, ...(await connected([await login(p)])) }
}

type Signer = Login['signer']
/// A batch of one call that an admin key signs and anyone sends, with no relayer.
async function act(wallet: Address, signer: Signer, { to, value = 0n, data = '0x' }: Call) {
  const read = { address: wallet, abi: webWalletAbi } as const
  const [, , version, , , salt] = await client.readContract({
    ...read,
    functionName: 'eip712Domain',
  })
  const nonce = await client.readContract({
    ...read,
    functionName: 'getNonce',
    args: [DIRECT_NONCE_KEY],
  })
  const at = Number((await client.getBlock()).timestamp)
  const executionCalldata = encodeExecutions([{ target: to, value, callData: data }])
  const message = { value, at, nonce, deadline: at + 600, executionCalldata, callGas: [0n] }
  const digest = executeDigest(message, s.config.chainId, wallet, BigInt(version), salt)
  const signatures = [{ key: signer.key, signature: await signer.sign(digest) }]
  const proofs = { signatures, calls: [], domainProof: [], paymasterProof: [] }
  const args = [AUTHORIZED_MODE, authorizedData(message, proofs)] as const
  await mined(await s.sender.writeContract({ ...read, functionName: 'execute', args, value }))
}
/// A root operation: the wallet queues it, and once its delay is over anyone runs it.
async function root(wallet: Address, signer: Signer, { data }: { data: Hex }) {
  await act(wallet, signer, calls.webWallet.queueRoot(wallet, data))
  await later(1)
  await send(calls.webWallet.executeRoot(wallet, keccak256(data)))
}
/// Links the account into the wallet, by a login of it that names the wallet.
async function link({ wallet, signer }: { wallet: Address; signer: Signer }, p: Person) {
  const names = walletTransactionData(s.config.chainId, wallet, wallet, '0x', admin)
  const { proof } = await prove(p, LINK_IDENTITY_DOMAIN, names)
  const fee = await client.readContract({
    address: s.page.registry,
    abi: walletRegistryAbi,
    functionName: 'quote',
    args: [p.platform, 1],
  })
  await act(wallet, signer, calls.webWallet.linkIdentity(wallet, fee, p.platform, 1, proof.payload))
  return fee
}

/// `test/mocks/SwapMocks.sol`, compiled by forge into a scratch directory.
let mocks: string | undefined
afterAll(() => mocks && rmSync(mocks, { recursive: true, force: true }))
async function mock(name: 'MockToken' | 'MockSwapRouter', args: unknown[], value = 0n) {
  if (!mocks) {
    const out = mkdtempSync(join(tmpdir(), 'swap-mocks-'))
    const build = ['build', '--contracts', '.', '--out', out, '--cache-path', join(out, 'cache')]
    execFileSync('forge', build, { cwd: join(import.meta.dirname, 'mocks'), stdio: 'ignore' })
    mocks = out
  }
  const artifact = JSON.parse(readFileSync(join(mocks, 'SwapMocks.sol', `${name}.json`), 'utf8'))
  const [abi, bytecode] = [artifact.abi as Abi, artifact.bytecode.object as Hex]
  const hash = await s.sender.deployContract({ abi, bytecode, args, value })
  return { address: (await mined(hash)).contractAddress as Address, abi }
}

describe('connect', { timeout: 240_000 }, () => {
  beforeAll(async () => {
    const up = await fetch(`${API}/health`).catch(() => undefined)
    if (up) s = await stack()
    else if (process.env.CI) throw new Error(`no stack under CI at ${API}`)
  })
  beforeEach((ctx) => ctx.skip(!s, `no relayer at ${API}; docker compose up --wait`))

  test('one login makes the wallet, links the handle and claims the ETH that repays it', async () => {
    const p = person()
    const wallet = await walletFor(client, s.page.registry, X, p.idNode)
    await deposit(p, s.native, ONE)
    expect(await balance(wallet)).toBe(0n)

    const done = await connected([await login(p)])
    expect(done).toMatchObject({ wallet, created: true, handle: 'linked', swapped: [] })
    expect([await handleOf(p), await waiting(p)]).toEqual([wallet, 0n])
    expect(done.holdings).toEqual([{ token: s.native, amount: ONE - done.cost }])
    expect(await balance(wallet)).toBe(ONE - done.cost)
  })

  test('an approved token that waits for the handle is swapped for the refund', async () => {
    // A token at 3000 a coin, and a router holding ETH to pay for it.
    const p = person()
    const { address: token, abi } = await mock('MockToken', [])
    const { address: router } = await mock('MockSwapRouter', [3_000_000_000n], ONE)
    const amount = 10_000_000n
    for (const [functionName, to] of [
      ['mint', s.sender.account.address],
      ['approve', s.page.escrow],
    ] as const) {
      const args = [to, amount]
      await mined(await s.sender.writeContract({ address: token, abi, functionName, args }))
    }
    await deposit(p, token, amount)

    const route = { token, fee: 500, router, quoter: router, weth: router }
    const done = await connected([await login(p)], { routes: { [s.config.chainId]: [route] } })
    // It sells exactly the allowance for at least the refund; the surplus stays.
    const [swap] = done.swapped
    expect(swap.ethOutMin).toBe(done.cost)
    const args = [done.wallet, router] as const
    const read = { address: token, abi: erc20Abi, functionName: 'allowance', args } as const
    expect(await client.readContract(read)).toBe(0n)
    expect(done.holdings).toEqual([
      { token: s.native, amount: (swap.amountIn * 10n ** 18n) / 3_000_000_000n - done.cost },
      { token, amount: amount - swap.amountIn },
    ])
  })

  test('a new device joins the wallet and adds an agent, which tips through the relayer', async () => {
    const user = await settled()
    const { wallet } = user
    const k = privateKeyToAccount(generatePrivateKey())
    // Caps over what anvil's fees quote; compose sets no L1 fee.
    const agent = agentPolicy({
      escrow: s.page.escrow,
      now: Number((await client.getBlock()).timestamp),
      relayer: s.config,
      maxFeePerGas: parseGwei('10'),
      l1Fee: 0n,
    })
    const before = await balance(wallet)
    const session = { key: k.address, policy: agent.policy }
    const again = await connected([await login(user.p)], { session })
    expect(again).toMatchObject({ wallet, created: false, handle: 'linked' })
    expect(await balance(wallet)).toBe(before - again.cost)
    expect(await sessionOf(wallet, user.key)).toMatchObject({ admin: true })
    const policyHash = policyHashOf(agent.policy)
    expect(await sessionOf(wallet, k.address)).toMatchObject({ admin: false, policyHash })

    // A session signs from the second after the one it is active from.
    await later(2)
    const [tip, tipped] = [parseEther('0.001'), person(GITHUB)]
    const args = [GITHUB, tipped.handleNode, s.native, tip] as const
    const { to, data } = calls.handleEscrow.deposit(s.page.escrow, tip, ...args)
    const held = await balance(wallet)
    const sent = await whenFree(() =>
      relaySession({
        relayerUrl: API,
        client,
        wallet,
        signer: { key: k.address, sign: (hash: Hex) => k.sign({ hash }) },
        session: agent,
        executions: [{ target: to, value: tip, callData: data }],
      }),
    )
    await waitFor(API, sent.id, { timeoutMs: 60_000 })
    expect(await waiting(tipped)).toBe(tip)
    // Repaid by the policy's refund leaf, all of it charged to the agent's allowance.
    const refunds = sent.executions.slice(1)
    expect(refunds.every((r) => isAddressEqual(r.target, s.config.relayer))).toBe(true)
    const refund = refunds.reduce((sum, r) => sum + r.value, 0n)
    expect(refund).toBe(sent.quote.minRefund + sent.quote.surcharge + sent.quote.debt)
    expect(await balance(wallet)).toBe(held - tip - refund)
    const spent = await client.readContract({
      address: wallet,
      abi: webWalletAbi,
      functionName: 'allowanceOf',
      args: [k.address, NATIVE_TOKEN],
    })
    expect(spent.spent).toBe(tip + refund)
  })

  test('a captured wallet is left for the next one, and the handle and later logins follow', async () => {
    const { p, wallet: lost } = await settled()
    const at = { client, registry: s.page.registry, platformId: X, idNode: p.idNode }
    const replacement = await replacementWallet(at)
    const { wallet, salt } = replacement
    expect([salt, wallet === lost]).toEqual([1n, false])
    await send({ to: wallet, value: ONE })
    expect(await handleOf(p)).toBe(lost)

    const moved = await connected([await login(p, replacement)], { replacement })
    expect(moved).toMatchObject({ wallet, created: true, handle: 'linked' })
    expect(await handleOf(p)).toBe(wallet)
    // Not the account's first wallet, so the page has to confirm it.
    const again = await login(p)
    await expect(connect({ ...s.page, ...again })).rejects.toBeInstanceOf(WalletUnconfirmed)
    expect(await connected([again], { wallet })).toMatchObject({ wallet, created: false })
  })

  test('of two logins made at once, the older is refused once the newer landed', async () => {
    const p = person()
    await deposit(p, s.native, ONE)
    const [older, newer] = [await login(p), await login(p)]
    await connected([newer])
    await report(p, older.observedAt)
    const late = whenFree(() => connect({ ...s.page, ...older }))
    await expect(late).rejects.toMatchObject({ name: 'StaleProof' })
  })

  test.each([2, 3])(
    'a wallet that takes %i platforms asks for each login, and connects by all',
    async (threshold) => {
      const user = await settled()
      const { p, wallet, signer } = user
      const accounts = [p, person(GITHUB), person(TELEGRAM)].slice(0, threshold)
      let loginFee = 0n
      for (const other of accounts.slice(1)) {
        loginFee += await link(user, other)
        await connected([await login(other)], { wallet })
      }
      await root(wallet, signer, calls.webWallet.setThreshold(wallet, threshold))
      for (const order of [accounts, [...accounts].reverse()]) {
        const logins = [await login(order[0])]
        for (const next of order.slice(1)) {
          const [first, ...more] = logins
          const e = await connect({ ...s.page, ...first, more, wallet }).catch((e) => e)
          expect(e).toBeInstanceOf(MoreSignersNeeded)
          const counted = logins.map((l) => l.proof.platformId)
          const needed = threshold - logins.length
          expect(e).toMatchObject({ wallet, threshold, needed, counted, linked: threshold })
          logins.push(await login(next))
        }
        expect(await connected(logins)).toMatchObject({ wallet, created: false, loginFee })
      }
    },
  )

  test('an account unlinked from one wallet connects to another, then to its own', async () => {
    const github = person(GITHUB)
    const entry = () => walletFor(client, s.page.registry, GITHUB, github.idNode)
    const own = await entry()
    for (const user of [await settled(), await settled()]) {
      const { wallet, signer } = user
      await link(user, github)
      expect(await connected([await login(github)], { wallet })).toMatchObject({ created: false })
      expect(await entry()).toBe(wallet)
      const unlink = calls.webWallet.unlink(wallet, identityOf(GITHUB, github.idNode))
      await root(wallet, signer, unlink)
      expect(await entry()).toBe(own)
    }
    await send({ to: own, value: ONE })
    expect(await connected([await login(github)])).toMatchObject({ wallet: own, created: true })
  })
})
