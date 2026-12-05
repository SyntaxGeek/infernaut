# Model pools

A pool is an operator-declared set of interchangeable physical models — the
same model warm on two devices, or one provider mirror and a local fallback
treated as equivalent by the operator. Clients address one stable name
(`pool/chat`); Infernaut picks a member per request and keeps a conversation
on that member. Pools exist to spread load, not to find the best model.

Pools deliberately do less than routes:

- no classifier, scoring, or similarity checks; the operator asserts member
  equivalence and Infernaut never verifies it;
- selection happens once, at request resolution; a request is never retried
  across members mid-flight (the proxy-once, no-implicit-fallback invariant);
- with no eligible member the request fails closed with
  `pool_no_eligible_member` (HTTP 503) and `fallback_attempted: false`;
- realm policy and the privacy lock are checked before any member is
  contacted, exactly as for direct requests;
- members stay visible: every response carries `x-infernaut-provider` and
  `x-infernaut-pool`, and telemetry events carry the `pool` field.

## Configuration

```toml
[[pools]]
id = "chat"
title = "Interchangeable chat replicas"
members = ["lmstudio/qwen3-14b", "llamacpp/qwen3-14b"]
allowed_realms = ["local"]    # empty = provider realms decide
selection = "affinity"        # affinity | least_loaded | round_robin
session_ttl_seconds = 900     # idle time before a conversation unpins
max_inflight = 8              # optional cap; unlimited by default
context_length = 131072       # optional contract; unproven members excluded
```

`members` accepts physical `provider/model` IDs only. Routes, aliases, other
pools, and audio models are rejected at validation, so pools can never nest or
drift into routing policy. The `pool` namespace is reserved: no provider may
use it as an ID.

## Selection

All strategies pick among members that are present in the live catalog, pass
realm and privacy checks, and satisfy the pool's `context_length` contract
(a member must report at least the contracted context; unreported context
fails closed). `max_inflight` defers saturated members, unless every member is
saturated, in which case the least-loaded member still serves rather than
denying.

- `affinity` (default): a conversation is pinned to its first member while it
  stays active. The conversation key folds the client identity, the optional
  `x-infernaut-session-id` header, and a stable prefix hash of the prompt
  contents, so growing transcripts keep selecting the same member. Pins expire
  after `session_ttl_seconds` idle. New conversations prefer the warm
  (already-loaded) member, then the one with fewest in-flight requests, then
  provider priority, then declared member order.
- `least_loaded`: every request re-picks on in-flight count, warm-first.
- `round_robin`: cycles over live members, skipping dead ones.

Pin state is in-memory only. A restart costs one cold prefill per active
conversation; there is no persistent session store.

## Referencing a pool

- directly: `"model": "pool/chat"` (`pool:chat` with colon publication);
- through an alias: `[[aliases]] target = "pool/chat"`, giving harnesses a
  durable `alias/...` name whose membership can change centrally;
- as a recipe slot target: `target = "pool/chat"`.

Route candidate lists cannot contain pools in this release; route ∋ pool is
backlog.

## Diagnostics

`infernaut config doctor` reports pools whose members have vanished
(`pool_member_unavailable`), pools with no live members
(`pool_no_available_members`), members outside the pool's realms, and members
that fail the context contract. Selection is logged once per request as
`pool member selected` with the member and the reason (`affinity_pin`,
`least_loaded_new_conversation`, `round_robin`, or `least_loaded`).
