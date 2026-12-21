# Cancun and Prague EELS conformance tests

The native `spectests` runner executes the Cancun and Prague state-test
fixtures published by the Ethereum Execution Layer Specifications project. Both
targets are pinned to release `tests@v21.0.3`; its metadata is recorded in
`spectests/fixtures-release.json`.

Download and verify the pinned fixture archive before extracting the fixture
index and both state-test directories:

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
  'fixtures/state_tests/for_cancun/*' \
  'fixtures/state_tests/for_prague/*'
```

Run each complete target in release mode from the repository root:

```bash
cargo run --release -p spectests -- \
  --fixtures .cache/eels-fixtures/tests-v21.0.3/fixtures \
  --target Cancun
cargo run --release -p spectests -- \
  --fixtures .cache/eels-fixtures/tests-v21.0.3/fixtures \
  --target Prague
```

Without `--case` filters, the runner verifies the release index and requires
all 11,569 Cancun cases and all 13,919 Prague cases. A run of the whole target
compares its result with the target's known-failure file, which lives next to
the runner:

- `spectests/known-failures/Cancun.txt` is empty: every Cancun case passes.
- `spectests/known-failures/Prague.txt` lists the 756 Prague cases that still
  fail, all of them waiting for `EIP-7702`: 672 that need it, and 84 that need
  both it and `EIP-2537`.

Every line of a known-failure file is a fixture ID and an EIP label, separated
by a space: the label is the last token, since a fixture ID may itself contain a
space. The file is sorted by fixture ID and lists each case once. The labels
are `EIP-2537`, the BLS12-381 precompiles at `0x0b` to `0x11`, and `EIP-7702`,
set code for EOAs. A case needs `EIP-2537` when it accesses one of those
addresses: by calling it, directly or through a delegation, by reading its code
or size, or by naming it as a `SELFDESTRUCT` beneficiary. A delegation that is
set to such an address but never used does not make the case need `EIP-2537`.
A case that needs both is labelled `EIP-7702`, because with the precompiles
present it keeps failing until EIP-7702 exists.

A full-target run exits 0 when its failing set is exactly the file, 1 when a
case outside the file fails, a listed case passes, or a listed case is not in
the target, and 2 when the fixtures or the file cannot be read. The command
prints the cases that differ, so the failure names what changed.

After reviewing the failures, rewrite the file from a run with:

```bash
cargo run --release -p spectests -- \
  --fixtures .cache/eels-fixtures/tests-v21.0.3/fixtures \
  --target Prague \
  --rewrite-known-failures
```

The rewrite drops the cases that now pass, keeps the label of every case that
still fails, and refuses a failing case that no line lists: which EIP such a
case waits for is a reviewer's decision, not the runner's. `--known-failures
<path>` reads and rewrites another file, such as a scratch copy. `--case
<fixture-id>` runs single cases and prints their failure detail; it checks the
cases that it selects against the file, without requiring the cases that it
does not select.

The runner decodes each transaction envelope and recovers its sender itself,
so that it needs no release beyond the published `ethereum` 0.18.2, and so
that it can decode EIP-7702 authorization tuples with the EIP's own bounds: a
chain ID below 2^256, a nonce below 2^64, a y parity below 2^8, and `r` and
`s` below 2^256. Decoding is structural: it reads the RLP shape and the field
widths, and the chain ID that a transaction commits to comes from that signed
envelope. Recovery applies the signature rules: a tuple's authority is
recovered only for a y parity of 0 or 1, a positive `r` below the curve order
and a positive `s` at most half of it. A recovered authority is checked against
the fixture's signer where the fixture states one.

The older test repositories and debugging workflow remain available through
the [legacy `jsontests` documentation](ethtests.md).
