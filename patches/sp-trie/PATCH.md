# Releasing shared trie cache allocations

Source: `substrate/primitives/trie` at SDK commit
`4fd8081b96595ff1341ba4e7754a21dd8a28bfb8` on `duniter-substrate-v1.22.3`.
The manifest expands the SDK workspace dependencies.

In `src/cache/shared_cache.rs`, resetting a cache replaces its LRU and limiter
with an empty instance using the original budgets. Dropping the old instance
outside the shared lock releases the backing table, cached allocations, and
the value limiter’s interned storage keys. Existing local caches retain their
normal read and write-back behavior. The shared cache can grow again on demand.
Revisit this patch when upgrading the SDK.

The value table receives 5% of the configured budget at production sizes. Small
explicit budgets retain up to the original 20% share, capped at 512 KiB for
this adjustment, so the smallest tables can still allocate entries. Value-cache entries
include the state root, limiting reuse across blocks. The node table receives
the remainder for content-addressed trie nodes shared across state roots.
