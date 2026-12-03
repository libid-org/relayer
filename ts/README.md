# Client e2e tests

End-to-end tests of `@libid/relayer-client` against this repo's compose stack.
The client lives in the libID monorepo, `ts/packages/relayer-client`;
`scripts/vendor-relayer-client.sh` fetches its source at the libID commit it
pins, and its usage is documented there.

The tests onboard a wallet repaid from escrowed ETH, one repaid from a token
swapped through a mock router (`test/mocks/SwapMocks.sol`), and one with an
agent's limited session (`agentPolicy`). A second key then signs in alone, and
the agent tips a handle below quorum twice: sent directly, then through
`relaySession`, repaid by the policy's refund leaf.

```sh
scripts/vendor-contracts-ts.sh      # @libid/contracts at the Cargo.toml pin
scripts/vendor-relayer-client.sh    # the client at the libID pin
pnpm -C ts install
pnpm -C ts test                     # the client's unit tests
docker compose up -d --wait --build
pnpm -C ts test:e2e
BASE_RPC_URL=... pnpm -C ts test:fork   # the client's swap routes on a Base fork
```

When the client is published to npm, the vendored copy gives way to that
version.
