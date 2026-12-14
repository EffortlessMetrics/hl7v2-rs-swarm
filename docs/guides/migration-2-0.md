# Migration 1.5.0 to 2.0.0

This guide covers every breaking change between `1.5.0` and `2.0.0` and the
exact code change that fixes each one. YAML/JSON profile files do **not**
need to change: all new fields have serde defaults, so old files still load.

## 1. Profile struct literals no longer compile

`SegmentSpec`, `ValueSet`, and `ProfileExplainSegment` gained public fields
and are now `#[non_exhaustive]`, so struct literals fail outside the
`hl7v2` crate:

```rust,ignore
// 1.5.0 — no longer compiles on 2.0.0.
let spec = SegmentSpec { id: "PID".to_string() };
```

On 1.5.0 these literals compile (note `ValueSet` has no `hl7_table` yet):

```rust,ignore
let spec = SegmentSpec { id: "PID".to_string() };
let set = ValueSet {
    path: "PID.5".to_string(),
    name: "PersonName".to_string(),
    codes: vec!["SMITH".to_string()],
};
```

Use the new constructors instead (equivalent defaults):

```rust,ignore
use hl7v2::conformance::profile::{ProfileExplainSegment, SegmentSpec, ValueSet};

let spec = SegmentSpec::new("PID").required(true).repetition(true);
let set = ValueSet::new("PID.5", "PersonName").hl7_table("HL70001");
let seg = ProfileExplainSegment::new("MSH").required(true);
```

Deserialization keeps working unchanged: `required`, `repetition`,
`hl7_table`, and `codes` all default when absent, so existing profile
YAML/JSON files load as before.

## 2. Handle `Error::MessageTooLarge`

`parse` and `parse_mllp` now reject inputs over 32 MiB and batch entry
points reject inputs over 256 MiB with the new `Error::MessageTooLarge`
variant. `Error` is an exhaustive enum, so `match` statements without a
wildcard arm fail to compile:

```rust,ignore
// Schematic: a real 1.5.0 program needs an arm per variant (or a wildcard);
// the point is that no arm mentions MessageTooLarge.
match hl7v2::parse(&bytes) {
    Ok(msg) => use_message(msg),
    Err(hl7v2::Error::InvalidCharset) => retry(),
    // …all other variants
}
```

Add the new arm (limits are exported for messaging and tests):

```rust,ignore
match hl7v2::parse(&bytes) {
    Ok(msg) => use_message(msg),
    Err(hl7v2::Error::MessageTooLarge { actual, max }) => {
        tracing::warn!(actual, max, "input exceeds parser limit");
    }
    Err(hl7v2::Error::InvalidCharset) => retry(),
}

// Limits: hl7v2::MAX_MESSAGE_SIZE (32 MiB), hl7v2::MAX_BATCH_SIZE (256 MiB).
```

If you previously matched with a wildcard arm, no change is needed, but
expect oversized inputs to arrive on the new variant instead of a generic
error.

## 3. ACK wire format changed

`hl7v2::ack` output changed in two fields:

- `MSH-9` is now `ACK^<original trigger>^ACK` (for example, `ACK^O01^ACK`
  for an `ORM^O01` order). It was previously `ACK^<first MSH-9 component>`
  (for example, `ACK^ORM` — the trigger was dropped, not preserved).
  Read only `MSH-9.2` if you need the trigger event.
- `MSH-10` is now a freshly generated control ID for each ACK. It was
  previously an echo of the original message's control ID.

Correlate ACKs with their original message via `MSA-2`, which still echoes
the original `MSH-10` control ID. Do not join on `MSH-10`.

## 4. `StreamError::ChannelError` removed

The streaming facade no longer has a `StreamError::ChannelError` variant.
Oversized input surfaces as `StreamError::MessageTooLarge { actual, max }`
and all other failures as `StreamError::ParseError`:

```rust,ignore
// 1.5.0 — remove the ChannelError arm on 2.0.0.
match err {
    StreamError::MessageTooLarge { actual, max } => too_large(actual, max),
    StreamError::ParseError(detail) => log_parse_error(&detail),
}
```

A zero `buffer_size` on the async builder is clamped to 1; there is no
rendezvous mode to opt into.

## 5. `persistent-cache` no longer pulls `sqlx`

The `persistent-cache` feature dropped the unused `sqlx` dependency; the
profile cache is an in-memory L1 LRU with no PostgreSQL tier. No code
change is needed unless you depended on `sqlx` appearing transitively
through this feature — depend on `sqlx` directly instead.

## Checklist

- [ ] Replace profile struct literals with `::new()` builders or
  deserialization.
- [ ] Add an `Error::MessageTooLarge` arm to exhaustive matches.
- [ ] Read ACK triggers from `MSH-9.2` and correlate on `MSA-2`.
- [ ] Drop `StreamError::ChannelError` arms.
- [ ] Depend on `sqlx` directly if you used it transitively.
