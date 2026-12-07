# cloude_pool - revised concept

Status: planned application. Only the M1a Rust foundation (persistent
namespace, no content storage) exists. This revision replaces superseded runtime, account-count, access, and
milestone assumptions; it does not claim a running product.

## 1. Product

Provide one authenticated filesystem for one owner, mountable on Linux and
Windows, with a browser-based admin interface. The namespace contains real
files and directories, including empty directories. Admin and mounted access
operate on the same logical tree and committed file versions.

Pool accounts within a host using Reed-Solomon parity. Mirror the same encoded
shards to selected hosts. Show desired protection separately from actual verified
copies. Let the owner add or remove a target host for a directory or a file.

Build the whole provider-independent application using local simulated hosts
before integrating real providers. See [requirements](requirements.md) and
[roadmap](roadmap.md); live provider work starts at M8, not at project startup.

## 2. Terms and topology

A **host** is one configured storage/mirror group. An **account** is one backend
identity within that group. A **provider failure domain** identifies correlated
risk; two host labels at the same provider are not necessarily independent.
A **stripe** is an encoded portion of a file version; a **shard index** identifies
one of its k+m encoded pieces. A **physical copy** is a shard on a host/account.

Account counts are independent. Hosts with 5, 8, and 13 accounts can coexist.
A 3+2 stripe uses five distinct eligible accounts on EACH selected host, chosen
from that host's own accounts. More accounts increase placement/capacity options,
not the stripe width. No global N, account-index alignment, or minimum-of-hosts
encoding rule is allowed.

Proposed fixed default: 3 data + 2 parity shards for normal files; 1+2 for files
below the existing 1 MiB small-file threshold. Store k/m and format version with
every stripe. An undersized host is blocked for that layout, not a reason to
reduce another host's protection. A host with three accounts can support 1+2,
not a complete 3+2 mirror. See [storage contract](decisions/0001-storage-contract.md).

## 3. Application structure

Use one Rust daemon, one SQLite metadata database, bounded workers, and local
staging/cache. Serve admin, management, and DAV routes from one HTTP server.
A small server-rendered admin UI avoids requiring a second runtime initially.
Do not add microservices, an external queue, custom mount drivers, or a Python
sidecar. Rust is the owner-selected language; start with one Cargo package and
shared application services. See [architecture](architecture.md),
[language decision](decisions/0002-language.md), and
[Rust implementation](rust-implementation.md) for candidate dependencies and gates.

Provider-specific code belongs behind a storage-account interface. Develop
localdisk and deterministic faulty implementations first. Their simulated hosts
must use the real namespace, codec, job runner, and policy logic, not an unrelated
demo implementation. They do not prove cloud-provider durability or feasibility.

## 4. Data and capacity

Encrypt authenticated frames, then encode once and copy the resulting immutable
shards to each desired host. Retain the original AES-GCM framing direction as a
candidate, but finalize nonce allocation, identity binding, keys, lengths,
padding, and test vectors before calling the format stable. Verify authentication
before exposing plaintext, including partial reads.

The existing target of roughly 32 MiB shard payloads (16-64 MiB configurable)
is a tuning candidate, not an asserted provider limit. Include all headers,
tags, and framing in object-size admission. Unknown limits are not unlimited.
Do not implement small-object packing until measurements justify it.

Use per-account free-byte and object-slot reservations, repair headroom, health,
and effective size limits. Choose distinct accounts locally to each host.
Nominal equal-capacity usable payload is A*S*k/(k+m), before overhead, reserves,
uneven capacities, and placement constraints; it is not guaranteed free space.
A full or undersized selected host can lag while another eligible target accepts
writes. This must be visible as incomplete protection, not falsely reported as a
complete mirror. The pool's full-mirror capacity is not the sum of mirror sizes.

## 5. Writes and reads

Stage a new version under bounded disk admission, frame/encrypt/encode it, record
upload intent, and place immutable shards. For the default server acknowledgment,
one SAME desired host must have all k+m shards of every stripe and the metadata
transaction must commit version visibility and retry/backfill intent. Different
first-complete hosts for different stripes do not satisfy that rule.

Other selected hosts follow through durable jobs. Preserve the previous committed
version during an interrupted overwrite. A local staging cache is not an
independent durable mirror. Losing the first complete host before another copy
exists can lose acknowledged data; optional stronger acknowledgment is an
explicit policy, not an invisible upgrade. See ADR 0001 for empty-file metadata.

Read any k distinct verified shard indexes of the correct stripe/version; use
healthy preferred copies and fall back across hosts. Duplicates of one index do
not count twice. Repair copies an identical verified shard before resorting to
reconstruction. Never transform an unavailable file into an empty file or a
namespace 404. See [failure handling](failure-handling.md).

A successful local application write through a cached mount is NOT necessarily
a successful DAV upload or server commit. Document and test that boundary in
[access and mounting](access-and-mounting.md).

## 6. Namespace, mirrors, and admin

Persist inode IDs, parent relationships, names, node type, timestamps, immutable
file versions, and directory metadata. Renames update the namespace, not immutable
shard headers. Expose one authoritative tree to WebDAV and the admin browser.

The root initially targets configured hosts. Per-host include/exclude/inherit
rules on directories/files override ancestors. Creating a directory stores a
real directory row even when empty. New children inherit current effective rules.
Adding a configured host updates the root target set through an explicit admin
operation and preview; lower exclusions still apply.

For a file, show each host, actual account placements, shard indexes, byte counts,
verification age, missing/unavailable copies, and job status. For a directory,
show aggregates and exceptions, not an invented single account assignment.
Provide Start mirroring, Repair missing copy, and Remove host actions. Removing
a host changes target policy AND schedules safe cleanup so reconciliation does
not recreate the deliberately removed copy. Preserve the logical directory/file.
See [namespace and mirrors](namespace-and-mirrors.md) for exact semantics.

## 7. Access control

One owner is not anonymous access. Require browser login and authenticated DAV
requests. Use separate revocable per-device app passwords for mounted clients;
these permit file operations, not host/account administration. Use TLS outside
explicit loopback-only development. Keep cloud account credentials, owner login,
mount credentials, and data-encryption keys separate. See
[access and mounting](access-and-mounting.md).

## 8. Outages, jobs, and deletion

Keep account auth, reachability, quota, and lifecycle as separate dimensions.
A logged-out account still has recorded data; a full account may remain readable.
Treat rate limits and outages as retryable conditions, not deletion evidence.
Use bounded retry/backoff, persistent jobs, reconciliation, and notifications.
Declared loss triggers repair; transient logout does not trigger an automatic
mass rebuild. Long outages need an explicit repair decision and safe destinations.

Before removing a host from a file, retain enough complete surviving mirrors to
satisfy its policy, with at least one by default. Copy and verify replacements
before deleting sources. A readability check based on a mixed set of shards is
not enough to assert a complete surviving mirror. Keep cleanup tombstones for
offline accounts; never purge unrelated account data or trash.

## 9. Recovery

SQLite, namespace manifests, format metadata, and accessible key recovery are
part of durability. Build local snapshot/restore and clean-machine simulation
before live hosts. Immutable shard scans can salvage bytes but cannot reliably
recover the latest committed tree, empty directories, rename, or deletion state.

Back up authenticated namespace/version state and a recovery envelope with no
circular dependency on encrypted credentials. Specify the recovery point of
snapshots. Restore must preserve mirror exclusions and tombstones; stale copies
must not resurrect deleted files. Invalidate old web sessions and mount secrets
on disaster restore unless a reviewed epoch/revocation mechanism proves safety.

## 10. Delivery and unresolved details

M1-M7 deliver local foundations, format/storage, authenticated mounting, admin,
mirror management, failure handling, restore drills, and resource/performance
tests without real accounts. M8 integrates and probes one approved provider at a
time; M9 runs the same acceptance scenarios against real providers with synthetic
data. Real data is not a substitute for completing recovery tests.

Still to decide in implementation: exact format/key hierarchy; approved dependency
versions and SQLite driver; explicit DAV finalization, atomic replacement,
durable locks and property coverage; precise
retry/grace budgets; portable name policy; measured default chunk/concurrency
sizes; and selected providers' permitted use and capabilities. The specs give
safe defaults and acceptance gates, not unearned implementation claims.
