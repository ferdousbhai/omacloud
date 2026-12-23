# Vendored rustic_core

crates.io rustic_core 0.13.0 plus the two patches in `vendor/upstream-patches`:

- `0001-pack-padding.patch`: `pack_padding` repo config option (Padmé padded packs)
- `0002-tree-splice.patch`: `Repository::splice_tree`, `TreeEdit`, `Repository::save_snapshot`

Applied with `patch -p3`; test hunks skipped (the crates.io package has no
tests). Drop this copy once both land upstream and a release includes them.

Changes of Omacloud's own, not meant for upstream:

- `repository.rs`: `Repository::open_with_config` opens with the master key
  and a config read before, which Omacloud keeps, so a sync doesn't list and
  read the config file again. `Repository::splice_tree_indexed` updates the
  in-memory `GlobalIndex` with newly written packs so warm repo reuse across
  burst pushes and retries needs no `LIST index/`.

- `commands/dump.rs`: a dump reads 4 blobs at once with 8 buffered, not
  pariter's default of a thread per CPU with twice that buffered, which held
  about 110 MB per file while a pull wrote several big files at once.

- `commands/prune.rs`: recognizes packs whose sole unused blob is a trailing
  Padmé padding blob (exact `padme(pack.size - pad_plain) == pack.size`) as
  fully used rather than `PartlyUsed`, so `tidy` and `compact` do not
  repeatedly repack live padded tree or data packs.

- `Cargo.toml`: `backon` uses `default-features = false, features = ["std-blocking-sleep"]`
  since `rustic_core` only calls `BlockingRetryable` (keeps `tokio` and `gloo-timers` out).
