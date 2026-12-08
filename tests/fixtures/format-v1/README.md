# Storage format v1 fixtures

Shard objects written by format v1 (ADR 0004), named
`<case>-s<stripe>-i<shard index>.bin`. `tests/format_fixtures.rs` decodes them
from every k-subset, checks that the encoder reproduces them exactly, and
rebuilds them independently from the documented layout.

| Case | Plaintext | Profile | Frames per stripe | Stripes |
|---|---|---|---|---|
| `one-two` | 3000 bytes, seed 1 | 1+2 | 16 | 1 |
| `three-two` | 66 536 bytes, seed 2 | 3+2 | 1 | 2 |

Shared parameters (test values, not secrets): data key bytes `00..1f`, key id 7,
pool id `11` x16, version id 42, salt `a5` x32. Plaintext comes from the
xorshift generator `data(len, seed)` in `tests/common/format.rs`.

Never regenerate or edit these files. If a dependency upgrade breaks them, the
upgrade changed the format. A deliberate format change gets a new format
version with its own fixtures.
