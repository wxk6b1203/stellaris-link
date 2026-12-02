# Release notes

## Unreleased

### `multicast.snooping` now defaults to `false`

Multicast replication remains enabled by default, but IGMP/MLD snooping is
now opt-in:

```toml
[multicast]
enabled = true
snooping = true   # enable only after every node is upgraded
```

Why: with snooping enabled, LSAs and controller snapshots carry the new
`mcast` subscription field. An older agent deserializes the document without
that field, re-serializes it, and consequently fails signature verification:

- P2P mode: the old node drops the LSA of the upgraded node;
- controller mode: every old member rejects the whole snapshot.

With `snooping = false`, `apply_local()` records no subscriptions, so the
serialized LSA/snapshot is byte-identical to the previous format and mixed
versions keep working. Disabling snooping restores the MVP behaviour: every
connected peer receives broadcast/multicast traffic.

**Migration:** if you rely on subscription filtering, set
`multicast.snooping = true` on every node only after the whole network has
been upgraded to a version that understands `mcast`. Enabling it logs a
startup warning. The netns and real-host multicast tests set this field
explicitly and are not affected by the default.

### Other fixes

- Per-recipient ACL evaluation now keys its fragment cache by peer and zone,
  so a verdict computed for one replicated recipient is not reused for
  another.
- Non-first IPv6 fragments are no longer inspected as ICMPv6/MLD headers;
  `fragment_offset` is normalized to octets.
- `cargo test --workspace`: 299 passed on macOS (300 on Linux).
