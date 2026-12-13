# Cancun EELS conformance tests

The native `spectests` runner executes the Cancun state-test fixtures published
by the Ethereum Execution Layer Specifications project. The suite is pinned to
release `tests@v21.0.3`; its metadata is recorded in
`spectests/fixtures-release.json`.

Download and verify the pinned fixture archive before extracting the fixture
index and Cancun state tests:

```bash
curl --fail --location --retry 3 \
  --output fixtures.tar.gz \
  'https://github.com/ethereum/execution-specs/releases/download/tests%40v21.0.3/fixtures.tar.gz'
echo '46bd48fb71a23da084218fe856fe442ab0c8d00c85c1c1aead0d2a965804fd24  fixtures.tar.gz' \
  | sha256sum --check --strict
mkdir -p .cache/eels-fixtures/tests-v21.0.3
tar --extract --gzip --file fixtures.tar.gz \
  --directory .cache/eels-fixtures/tests-v21.0.3 \
  --wildcards \
  fixtures/.meta/index.json \
  'fixtures/state_tests/for_cancun/*'
```

Run the complete pinned Cancun target in release mode:

```bash
cargo run --release -p spectests -- \
  --fixtures .cache/eels-fixtures/tests-v21.0.3/fixtures \
  --target Cancun
```

Without `--case` filters, the runner verifies the release index and requires
all 11,569 Cancun cases. Any missing or failed case fails the command, making
this invocation the full Cancun conformance gate used in CI. For focused
debugging, repeat `--case <fixture-id>` and optionally set `--jobs <count>`.

The runner decodes each transaction envelope and recovers its sender itself,
so that it needs no release beyond the published `ethereum` 0.18.2, and so
that the Prague target can decode EIP-7702 authorization tuples with the EIP's
own bounds.

The older test repositories and debugging workflow remain available through
the [legacy `jsontests` documentation](ethtests.md).
