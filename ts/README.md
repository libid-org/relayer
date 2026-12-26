# Client e2e tests

End-to-end tests of `@libid/relayer-client` against this repo's compose stack.
The client lives in the libID monorepo, `ts/packages/relayer-client`;
`scripts/vendor-relayer-client.sh` fetches its source at the libID commit it
pins, and its usage is documented there.

The tests run `connect` as a page does, each for a new user:

- a first login makes the wallet, links the handle and claims the escrowed ETH
  that repays the relayer, or a token swapped for it through a mock router
  (`test/mocks/SwapMocks.sol`);
- a login on a new device adds an agent's limited session (`agentPolicy`), which
  tips a handle through `relaySession`;
- a captured wallet is left for the person's next one, with the handle;
- an older login is refused after a newer one;
- a wallet that takes two platforms, or three, asks for each further login;
- an account unlinked from one wallet connects to another, then to its own.

The stack's verifiers check no proof: each test tells them whom a login names
and when. The client's own rules are its unit tests'.

```sh
scripts/vendor-contracts-ts.sh      # @libid/contracts at Cargo.toml's stack-contracts pin
scripts/vendor-relayer-client.sh    # the client at the libID pin
pnpm -C ts install
pnpm -C ts test                     # the client's unit tests
docker compose up -d --wait --build
pnpm -C ts test:e2e
BASE_RPC_URL=... pnpm -C ts test:fork   # the client's swap routes on a Base fork
```

Which pins move when the contracts are released is in the
[relayer's README](../README.md#build). When the client is published to npm, the
vendored copy gives way to that version.
