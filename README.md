# goodhart-gate

A gate between an optimizer and its held-out evaluations. `SPEC.md` is its contract and the
source of truth: what the gate is for, its rules (`rule:gate.*`), what a deployment must
provide, and the questions still open (GQ-numbered, §10).

**Status:** contract Draft v0.3, crate 0.3.0, unpublished. SPEC.md §10 lists what is still
open before an agent first uses the gate.

It builds on Unix only (SPEC.md, "Code").

## Where it came from

Until 2026-12-17 this was `crates/goodhart-gate/` and `scripts/goodhart-gate/` in
[via-balaena/brightfield](https://github.com/via-balaena/brightfield). The first commit here
is those files as of Brightfield commit `7aabf8c`. Their earlier history, with each review
finding and its referent, is in Brightfield's pull requests
[#8](https://github.com/via-balaena/brightfield/pull/8) (the contract) and
[#10](https://github.com/via-balaena/brightfield/pull/10) (the code).

## Checks

`.github/workflows/quality-gate.yml` runs these on the compiler `rust-toolchain.toml` pins:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo build --all-targets --locked
cargo test --locked
python3 -I scripts/check.py vectors
```

A conformance vector counts only when the crate and `scripts/check.py`, an independent
reference in Python, agree on it (SPEC.md, GQ8).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
