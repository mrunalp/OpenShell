---
authors:
  - "@mrunalp"
state: review
links:
  - https://github.com/ai-openshell/openshell/issues/6097
  - https://github.com/ai-openshell/openshell/pull/6098
---

# RFC 0027 - gRPC and Stored Policy Field Validation

## Summary

This RFC defines **release `X`** as the first OpenShell release that enforces
strict server-side unknown-field and unknown-enum validation on
`openshell-gateway` across two protobuf boundaries, paired with a Gateway-First
default upgrade order and a patch-train protobuf freeze:

1. **Ingress gRPC frames**: Every public and dual-authenticated RPC (`auth_mode`
   `"unauthenticated"`, `"bearer"`, `"operator"`, and `"dual"`), plus **every
   RPC regardless of `auth_mode` whose request schema reaches a policy type**
   (including `SubmitPolicyAnalysis`), inspects uncompressed wire frames against
   `FileDescriptorSet` before `prost` or Gateway Interceptors decode them,
   rejecting unknown field tags or unrecognized `proto3` enum integers with
   `INVALID_ARGUMENT` (`UNKNOWN_PROTOBUF_FIELD`).
2. **Persistence boundary for policies and drafts**: Storage loaders validate
   raw protobuf bytes for stored policy revisions, global policy settings,
   `DraftChunkPayload` (`draft_chunk_record_from_parts`), and
   `StoredProviderProfile` endpoints before `prost` decodes or re-encodes them,
   while `Sandbox` read-modify-write paths preserve `Sandbox.spec.policy` raw
   wire bytes unchanged across unrelated updates and fail closed (`not
   admitted`) whenever an older gateway evaluates a newer policy.

During `0.x`, non-policy internal runtime and HA peer RPCs (`auth_mode`
`"sandbox"`, `"peer"`, and `"supervisor"`) remain exempt behind capability
negotiation. At `1.0.0`, once internal gateway-bound requests adopt two-step
minor staging or handshake gating, those exemptions are removed so every gateway
RPC is uniformly `strict`.

## Motivation

OpenShell fails closed on unknown fields across authored configuration and
policy files (`openshell-policy-schema`,
[RFC 0003](../0003-gateway-configuration/README.md), and driver TOML tables all
use `#[serde(deny_unknown_fields)]`). Protobuf boundaries behave the opposite
way: `prost` silently discards unrecognized wire tags and decodes unknown enum
integers as raw `i32` values.

Silent dropping creates four hazards under version skew:

1. **Silent restriction loss on writes and advisor drafts.** When a newer CLI,
   SDK, raw gRPC client, sandbox-authenticated `UpdateConfig` caller, or
   supervisor calling `SubmitPolicyAnalysis` sends an optional restriction or
   setting that an older gateway predates—such as a GraphQL `field_rules`
   constraint on an allow rule, a sandbox restart policy, or a service
   authorization mode—`prost` strips the unknown tag before handler or draft
   persistence code runs. Encoding per-feature markers inside unrelated
   validated enums (such as `NetworkEnforcementMode`) protects only clients that
   set the marker and adds synthetic enum variants for every new restriction.
2. **Silent restriction loss across persistence reads and read-modify-writes.**
   If an `N+1` gateway stores a restricted `SandboxPolicy` or draft chunk in
   shared storage, an `N` replica during a rollout—or an `N` gateway after a
   rollback—discards unknown fields inside `draft_chunk_record_from_parts`
   (`DraftChunkPayload::decode` followed by `proposed_rule.encode_to_vec()`),
   `decode_stored_policy`, or unrelated `Sandbox` updates
   (`Store::update_message::<Sandbox>`), either delivering a broadened policy or
   erasing `Sandbox.spec.policy` restrictions in the database.
3. **Pre-dispatch erasure in Gateway Interceptors.** When
   [RFC 0010](../0010-gateway-interceptors/README.md) interceptors are active,
   `ProtoJsonCodec` decodes incoming frames into `prost_reflect::DynamicMessage`,
   converts to `ProtoJSON`, and re-encodes
   (`crates/openshell-gateway-interceptors/src/runtime.rs`), erasing unknown
   tags before typed handlers run.
4. **Durable request admission collisions.** `mutation_replay::fingerprint`
   (`crates/openshell-server/src/grpc/mutation_replay.rs`) hashes only known
   descriptor fields. Without pre-admission rejection, two requests sharing a
   `request_id` that differ only in an unknown field hash identically and replay
   the first outcome instead of returning `REQUEST_ID_PAYLOAD_MISMATCH`.

In addition, [RFC 0014](../0014-release-stability/README.md) allows additive
changes in patch releases even though `openshell_sdk::raw` exposes
non-`#[non_exhaustive]` `prost` structs and `tonic` server traits, and OpenShell
lacks a published component upgrade order. Confining protobuf additions to minor
trains (`feat:`) and defining the release `X` rollout contract lets OpenShell
enforce fail-closed validation during `0.x` without waiting for `1.0.0`.

## Non-goals

- Adding a per-request validation mode header (`warn` or `ignore`). Loosening
  `strict` later with an opt-in header remains backward-compatible if a concrete
  multi-gateway orchestrator ever requires best-effort passthrough.
- Removing the non-policy `"sandbox"`, `"peer"`, and `"supervisor"` RPC
  exemptions before `1.0.0`; `0.x` retains single-release iteration and existing
  collector upgrade rules on internal runtime protocols.
- Rejecting unknown fields in gateway *responses* decoded by clients; SDKs keep
  standard `proto3` response tolerance so gateway upgrades do not break older
  clients.
- Inspecting caller-defined map keys inside `google.protobuf.Struct` fields such
  as `SandboxTemplate.driver_config`
  ([RFC 0006](../0006-driver-config-passthrough/README.md)) or
  `MiddlewareBinding.config`
  ([RFC 0009](../0009-supervisor-middleware/README.md)), which are validated by
  the owning driver or middleware.
- Redesigning `openshell_sdk::raw` `#[non_exhaustive]` attributes or separating
  non-policy durable protobuf schemas before `1.0.0`.

## Proposal

### Ingress scope and policy-input override

Ingress validation disposition is computed statically per compiled RPC from
`DescriptorAuthTable` (`crates/openshell-server/src/auth/descriptor_authz.rs`)
and the method's transitive input message closure in
`openshell_core::FILE_DESCRIPTOR_SET`:

- **Validated RPCs (`strict`)**:
  1. Every method on `openshell.v1.OpenShell`, `openshell.v1.SandboxUpdates`,
     and `openshell.v1.ServiceDiscovery` whose `auth_mode` is
     `"unauthenticated"`, `"bearer"`, `"operator"`, or `"dual"` (all principals,
     covering sandbox-authenticated `UpdateConfig`).
  2. **Policy-bearing override (all `auth_mode`s)**: Every gateway RPC whose
     transitive request closure reaches `openshell.sandbox.v1.SandboxPolicy`,
     `openshell.sandbox.v1.NetworkPolicyRule`, or
     `openshell.sandbox.v1.NetworkEndpoint`. In the current schema this captures
     `SubmitPolicyAnalysis` (`auth_mode: "sandbox"`, carrying
     `ProposedPolicyChunk.proposed_rule`), ensuring draft proposals from a newer
     supervisor cannot lose restriction fields before persistence.
- **Exempt non-policy internal RPCs during `0.x` (`ignore` until `1.0.0`)**:
  Methods with `auth_mode` `"sandbox"`, `"peer"`, or `"supervisor"` whose input
  closure contains no policy types, plus `grpc.reflection.*`.

Across the ten streaming RPCs in the compiled gateway descriptors, the ingress
dispositions are:

| Service / Method | Streaming shape | `auth_mode` | `0.x` disposition | `1.0.0` disposition |
| --- | --- | --- | --- | --- |
| `OpenShell/ExecSandbox` | Server-streaming (`ExecSandboxRequest`) | `bearer` | `strict` | `strict` |
| `OpenShell/WatchSandbox` | Server-streaming (`WatchSandboxRequest`) | `bearer` | `strict` | `strict` |
| `ServiceDiscovery/WatchServiceRoutes` | Server-streaming (`WatchServiceRoutesRequest`) | `bearer` | `strict` | `strict` |
| `OpenShell/ExecSandboxInteractive` | Bidirectional (`stream ExecSandboxInput`) | `bearer` | `strict` (every frame) | `strict` |
| `OpenShell/ForwardTcp` | Bidirectional (`stream TcpForwardFrame`) | `bearer` | `strict` (every frame) | `strict` |
| `OpenShell/PushSandboxLogs` | Client-streaming (`stream PushSandboxLogsRequest`) | `sandbox` | `ignore` | `strict` |
| `OpenShell/ConnectSupervisor` | Bidirectional (`stream SupervisorMessage`) | `sandbox` | `ignore` | `strict` |
| `OpenShell/RelayStream` | Bidirectional (`stream RelayFrame`) | `sandbox` | `ignore` | `strict` |
| `OpenShell/PeerRelay` | Bidirectional (`stream PeerRelayFrame`) | `peer` | `ignore` | `strict` |
| `SupervisorHost/Attach` | Bidirectional (`stream HostMessage`) | `supervisor` | `ignore` | `strict` |

### Frame reassembly, compression, and wire scanning

```mermaid
flowchart LR
    A["HTTP/2 DATA Chunks"] --> B["AuthGrpcRouter (DescriptorAuthTable + Policy Closure)"]
    B -->|"non-policy sandbox, peer, supervisor (0.x), reflection"| F["Typed Tonic Dispatch"]
    B -->|"strict RPCs"| C["gRPC Frame Reassembler & Wire Scanner"]
    C -->|"compressed != 0"| G["UNIMPLEMENTED"]
    C -->|"len > route max_decoding_message_size"| H["RESOURCE_EXHAUSTED"]
    C -->|"unknown tag or enum value"| D["INVALID_ARGUMENT (UNKNOWN_PROTOBUF_FIELD)"]
    C -->|"valid known schema"| E["GatewayInterceptorGrpcService"]
    E --> F
```

The validator wraps the request `BoxBody` in `crates/openshell-server/src/multiplex.rs`
after authentication and rate limiting, and **ahead of**
`GatewayInterceptorGrpcService` and `tonic` decoding:

- **Incremental HTTP/2 frame reassembly and route-specific limits**: HTTP/2
  `DATA` chunks may split one 5-byte-prefixed gRPC frame (`[compressed_flag: u8,
  length: u32_be, payload]`) across multiple chunks or coalesce several
  streaming frames into one chunk. The body wrapper reassembles one gRPC frame
  at a time without buffering an entire stream:
  - If `compressed_flag != 0` (or `grpc-encoding` other than `identity` is
    present), reject immediately with `Code::Unimplemented`, matching existing
    `OpenShellServer` and `GatewayInterceptorGrpcService` (`GrpcFrame::decode`)
    behavior so compressed frames cannot bypass scanning.
  - Read `length` from the 5-byte header before allocating and compare it
    against **the same per-route decoding limit configured on that route's
    `tonic` server**: `MAX_GRPC_DECODE_SIZE` (`1 MiB`) for `OpenShell`,
    `SandboxUpdates`, and `ServiceDiscovery`, and
    `pool_limits().max_host_message_bytes()` (up to `4 MiB`) on
    `SupervisorHost/Attach` so `1.0.0` graduation preserves valid host frames.
    Exceeding the route limit fails with `Code::ResourceExhausted`.
  - On unary and server-streaming RPCs, reject a truncated trailing frame or a
    second gRPC frame before end-of-stream with `Code::InvalidArgument`.
- **Descriptor-guided wire walk**: For each uncompressed frame payload, walk
  `(field_number, wire_type)` keys against the method's input
  `MessageDescriptor`:
  - Length-delimited (`wire_type == 2`) fields of `Kind::Message` recurse into
    the child `MessageDescriptor` (including map entry tag `2` when map values
    are messages). Scalar `Kind::Bytes` and `Kind::String` fields (including
    `ExecSandboxInput.stdin` and `TcpForwardFrame.data`) advance `offset += len`
    in `O(1)` without scanning payload bytes.
  - `google.protobuf.Struct`, `Value`, and `ListValue` validate only their own
    wrapper tags, leaving caller-authored string keys inside `driver_config` or
    middleware config untouched.
  - Any `field_number` absent from `MessageDescriptor::get_field` records an
    unknown-tag violation (noting whether the tag lies in a `reserved_range`).
  - On scalar, repeated, packed repeated, or map-value `Kind::Enum(enum_desc)`
    fields, any varint absent from `EnumDescriptor::get_value` records an
    unknown-enum violation.
  - Recursion caps message nesting at depth `32` and stops collecting after `16`
    violations.

### Persistence-boundary validation, capability discovery, and supervisor delivery

Across `DURABLE_ROOTS` (`crates/openshell-server/src/storage_proto.rs`), five
durable roots transitively reach `SandboxPolicy`, `NetworkPolicyRule`, or
`NetworkEndpoint`. Validation or raw-byte preservation runs **at the persistence
boundary before `prost` decodes or re-encodes wrapper messages**:

1. **`DraftChunkPayload` (`draft_chunk_record_from_parts` in
   `crates/openshell-server/src/policy_store.rs`)**: Scan raw `DraftChunkPayload`
   bytes on tags `2` (`proposed_rule`), `17` (`current_effective_policy`), and
   `18` (`candidate_effective_policy`) *before* `DraftChunkPayload::decode`
   decodes and re-encodes `proposed_rule`. Unknown policy fields fail decoding
   so neither `GetDraftPolicy` nor `ApproveDraftChunk` ever sees a stripped
   rule.
2. **`PolicyRevisionPayload` (`policy_store.rs`) and global policy settings
   (`GLOBAL_SETTINGS_OBJECT_TYPE` in `grpc/policy.rs`)**: Scan raw
   `SandboxPolicy` bytes prior to `prost` decoding, permitting only the legacy
   pre-`0.1.0` `NetworkBinary` tag `2` (`advisor_proposed` varint) migration.
3. **`StoredProviderProfile` (`provider_profile_sources.rs`)**: Scan raw
   `StoredProviderProfile` bytes on `profile.endpoints` (`NetworkEndpoint`)
   prior to `StoredProviderProfile::decode` so stored custom profiles cannot
   drop endpoint restrictions on older gateways.
4. **`Sandbox` records (`Sandbox.spec.policy` across read-modify-writes)**:
   `Sandbox` rows are read and rewritten outside `grpc/policy.rs` by
   `Store::update_message::<Sandbox>` (`persistence/mod.rs`), `sandbox_image.rs`,
   `project_policy_revision_onto_sandbox` (`policy_store.rs`), and status or
   lease transitions. Two rules apply:
   - **Preserve on unrelated updates**: Any `Sandbox` read-modify-write path
     that does not intentionally replace `spec.policy` extracts the original raw
     `SandboxSpec.policy` wire slice (tag `2` → tag `7`) before `Sandbox::decode`
     and splices those exact bytes back into the encoded `Sandbox` payload prior
     to `put` / `put_if`. An `N` gateway updating status, labels, annotations,
     or image state on a sandbox created by `N+1` therefore leaves `N+1`
     `spec.policy` bytes intact in storage.
   - **Validate before policy use**: Every path that reads `Sandbox.spec.policy`
     to evaluate, canonicalize, backfill-compare, or deliver policy scans the
     raw `spec.policy` bytes first and returns `Status::failed_precondition` on
     unknown tags or enum values.

When a stored policy or profile fails persistence-boundary scanning during
policy evaluation or delivery, configuration delivery marks the configuration
**not admitted**: starting sandboxes wait before workload execution, and running
supervisors apply `policy_validation_failure_mode` (`fail_closed` blocks new
egress; `retain_last_valid` keeps the last admitted revision).

For early client diagnostics, `GetGatewayInfoResponse` adds `repeated string
supported_policy_capabilities` using the same `openshell.policy.<feature>.v<N>`
strings that supervisors advertise. Discovery remains advisory across HA
replicas; ingress and persistence-boundary scanning enforce the gateway write
and storage boundaries.

An upgraded gateway can also understand a policy restriction that a running
supervisor predates. Before delivering an effective policy to a supervisor, the
gateway must check the target supervisor's advertised `supported_capabilities`
via `require_policy_capabilities` (`crates/openshell-server/src/grpc/policy.rs`,
modeled on `openshell.policy.cedar.v1`) on **both** delivery paths:

- **Poll (`GetSandboxConfig` with a sandbox principal)**: Reject delivery with
  `Status::unimplemented` rather than returning an empty or stripped fallback
  configuration.
- **Push (`ConnectSupervisor` bootstrap in `config_delivery/session.rs` and
  `ConfigUpdate` in `config_delivery/mod.rs`)**: Deliver an **unadmitted**
  configuration (`BuiltSandboxConfig::Rejected` / `unadmitted_sandbox_config`) so
  starting sandboxes wait for admission and running supervisors apply
  `policy_validation_failure_mode`.

Every new policy restriction must declare a capability requirement checked by
`require_policy_capabilities`. A feature may omit this check only once the
minimum supported supervisor version across all supported configurations
guarantees enforcement; such features must be documented explicitly as part of
the baseline.

### Structured error contract, status propagation, and `request_id` admission

An ingress frame failing wire validation returns `Code::InvalidArgument` with
standard status details matching `docs/sdk/api-errors.mdx`:

- `google.rpc.ErrorInfo`: `reason: "UNKNOWN_PROTOBUF_FIELD"`, `domain:
  "openshell.nvidia.com"`, `metadata: { "gateway_version":
  "<openshell_core::VERSION>" }`.
- `google.rpc.BadRequest`: up to `16` `FieldViolation` entries (`<dotted_path>#<tag>`
  for unknown or reserved tags; `<dotted_path>` for unrecognized enum values,
  omitting the numeric value on `[(openshell.options.v1.secret) = true]`
  fields).

> **Security invariant:** Error details, OCSF/tracing logs, and metrics never
> echo raw wire bytes or scalar values of unknown tags.

To ensure clients receive the exact `Status` code and `grpc-status-details-bin`
rather than a generic `INTERNAL` wrapper or silent stream close:

- The request `BoxBody` validator yields `Err(Box::new(status))` carrying the
  constructed `tonic::Status`, which `tonic::Status::from_error` unboxes
  without losing status details.
- `collect_intercepted_grpc_body` (`crates/openshell-server/src/multiplex.rs`)
  downcasts `tonic::Status` from body `BoxError`s before falling back to
  `Status::internal`, preserving `INVALID_ARGUMENT`, `UNKNOWN_PROTOBUF_FIELD`,
  and `BadRequest` details when Gateway Interceptors are enabled.
- `handle_exec_sandbox_interactive` (`crates/openshell-server/src/grpc/sandbox.rs`)
  propagates `input_stream.message().await?` directly instead of wrapping
  first-frame stream errors in `Status::internal`, and
  `bridge_forward_tcp_stream` forwards inbound stream validation `Status` errors
  on its outbound response channel before closing the relay.

Durable request admission (`request_id`) has two distinct outcomes depending on
whether admission has already occurred:

- **Rejected before admission** (all unary mutations, `ExecSandbox`, and the
  initial `Start` frame of `ExecSandboxInteractive`): Validation fails before
  `mutation_replay::run` executes. No admission record is written, and the
  caller's `request_id` remains unused and reusable.
- **Rejected after admission** (a subsequent frame of `ExecSandboxInteractive`
  after the `Start` frame was admitted and execution began): Validation aborts
  the stream with `INVALID_ARGUMENT` (`UNKNOWN_PROTOBUF_FIELD`) **without**
  clearing or rolling back the persisted admission record. Reusing that
  `request_id` follows existing `ExecSandboxInteractive` replay rules
  (`REQUEST_OUTCOME_UNCERTAIN` while non-terminal, or
  `REQUEST_STREAM_UNAVAILABLE` once terminal).

Rejected ingress frames increment
`openshell_server_grpc_unknown_fields_total{service, method}`, and persistence
scan failures increment
`openshell_server_stored_policy_unknown_fields_total{source}`.

### Release `X` boundary, upgrade order, and patch freeze

1. **First protected release (`X`) and pre-`X` deployments**:
   - Let **release `X`** be the first OpenShell release shipping this RFC's
     ingress and persistence-boundary scanner.
   - An individual write (including from a raw client) receives unknown-field
     protection only when handled by a gateway at `>= X`. A deployment provides
     the full write and stored-read guarantee only after **every** gateway
     eligible to serve writes or read shared storage runs `>= X` and rollback
     targets `< X` are retired.
   - **Pre-`X` coexistence and rollback**: While any live gateway or supported
     rollback target runs `< X`, a new policy restriction cannot rely on strict
     wire decoding alone; it must either carry a pre-`X`-rejected marker (such
     as `#5996`'s `NetworkEnforcementMode` value) or remain gated behind an
     operator activation step until `< X` gateways are drained. Rolling back to
     `< X` while post-`X` restricted policies or drafts exist in storage is
     unsupported and must be blocked operationally.
2. **Default Gateway-First upgrade order (`N` → `N+1`, compatible pairs with
   `N >= X`)**:
   1. **Default order**: Upgrade all `openshell-gateway` replicas to `N+1` first
      (holding off `N+1`-only API fields and policies until every replica is at
      `N+1`), then upgrade `openshell-supervisor` deployments and sandbox
      supervisors, then enable `N+1` policies or features once targeted
      supervisors advertise support.
   2. **Connection-specific `0.x` exceptions**: Where an older runtime or driver
      rejects new gateway-issued launch material—specifically collector
      `headers`/`headers_file` and collector TLS files documented in
      `docs/how-it-works/gateways/configuration.mdx`—operators must upgrade
      supervisors and external compute drivers *with or before* the gateway
      before enabling those collector settings. Keeping non-policy `"sandbox"`
      and `"supervisor"` RPCs exempt during `0.x` allows those supervisor-first
      connections to succeed against `N` gateways.
   3. **Rollback (`N+1` → `N`, `N >= X`)**: Before downgrading gateways to `N`,
      replace or remove policies, drafts, and custom profiles that use `N+1`
      restrictions; otherwise `N` gateways refuse admission on affected
      policies (`fail_closed` blocks new egress; `retain_last_valid` retains the
      prior admitted revision, which may be broader than the rejected `N+1`
      revision).
3. **Three-state release-train check (`none`, `patch`, `minor`)**:
   - `tasks/scripts/check_proto_compatibility.py` replaces the boolean
     `allows_breaks` predicate in `train_policy()` with an explicit three-state
     train classification:
     - `none` (no active `-pre.N` tag newer than the latest stable tag): **Allow
       additive**, backward-compatible `proto/` changes (`buf breaking` `FILE`
       passes; breaking changes forbidden) so a `feat:` PR can merge to `main`
       and establish the next minor pre-release train.
     - `patch` (active `X.Y.(Z+1)-pre.N` train or patch tag qualification):
       **Freeze `proto/`**—reject both breaking and additive descriptor changes
       (new services, RPCs, messages, fields, or enum values).
     - `minor` (active `X.(Y+1).0-pre.N` train or minor tag qualification):
       **Allow additive** `proto/` changes (plus documented breaks as warnings
       during `0.x`; additive-only within `1.x`).
4. **Graduating to `1.0.0`**: Before `1.0.0`, OpenShell migrates collector
   launch-credential extensions to Gateway-First and adopts two-step minor
   staging or handshake gating on internal gateway-bound requests
   (`SupervisorMessage`, `HostMessage`, `Report*`, `Peer*`), removing the
   remaining `"sandbox"`, `"peer"`, and `"supervisor"` exemptions at `1.0.0`.

## Implementation plan

1. **Shared wire scanner and `Sandbox` byte splicer (`openshell-server`)**:
   Implement the descriptor-guided wire scanner (unknown tags, reserved tags,
   unrecognized enum values, depth/violation bounds, secret redaction) and raw
   `Sandbox.spec.policy` byte preservation helper.
2. **Streaming-aware ingress wrapper and status propagation (`openshell-server`)**:
   Insert the incremental 5-byte gRPC frame reassembler and scanner in
   `multiplex.rs` ahead of `GatewayInterceptorGrpcService`, enforce
   `compressed_flag == 0` (`UNIMPLEMENTED`) and each route's effective
   `max_decoding_message_size` (`RESOURCE_EXHAUSTED`), downcast `tonic::Status`
   in `collect_intercepted_grpc_body`, propagate stream `Status` errors directly
   in `handle_exec_sandbox_interactive` and `bridge_forward_tcp_stream`, wire
   the `DescriptorAuthTable` + policy-closure disposition table (including
   `SubmitPolicyAnalysis`), and verify completeness with a compiled-descriptor
   inventory test.
3. **Persistence-boundary protection, discovery, and supervisor delivery**: Wire
   raw-byte scanning into `draft_chunk_record_from_parts`,
   `PolicyRevisionPayload`, global policy settings, `StoredProviderProfile`, and
   `Sandbox.spec.policy` policy readers; preserve `Sandbox.spec.policy` wire
   bytes across unrelated `Sandbox` read-modify-writes; add a `DURABLE_ROOTS`
   closure test in `storage_proto.rs`; add `supported_policy_capabilities` to
   `GetGatewayInfoResponse`; and enforce `require_policy_capabilities` across
   both poll (`GetSandboxConfig`) and push (`ConnectSupervisor` bootstrap and
   `ConfigUpdate`) delivery.
4. **Three-state CI check, docs, and acceptance suite**: Update
   `check_proto_compatibility.py` (`none` / `patch` / `minor`) with unit tests,
   document release `X`, upgrade order, and `UNKNOWN_PROTOBUF_FIELD` in
   [RFC 0014](../0014-release-stability/README.md),
   `docs/about/support-matrix.mdx`, `proto/README.md`, and
   `docs/sdk/api-errors.mdx`, and land the acceptance test suite:
   - **Positive `(N, N+1)` rollout compatibility**: An `N` client updates a
     policy using existing `N` features through both an `N` and an `N+1`
     gateway, and an `N` supervisor receives and enforces the updated policy.
   - **Supervisor capability refusal on push and poll**: An `N+1` gateway
     accepts a policy requiring an `N+1` capability, delivers it to an `N+1`
     supervisor advertising that capability, and refuses delivery (`UNIMPLEMENTED`
     on `GetSandboxConfig` poll; unadmitted configuration on `ConnectSupervisor`
     push) to an `N` supervisor missing that capability.
   - **Ingress skew rejection and client-visible status details**: Unknown
     policy/request fields return client-visible `Code::InvalidArgument` with
     `ErrorInfo.reason == "UNKNOWN_PROTOBUF_FIELD"` and `BadRequest` field
     violations across unary RPCs (both with and without Gateway Interceptors
     enabled), sandbox-called `UpdateConfig`, `SubmitPolicyAnalysis`,
     `ExecSandboxInteractive` (verifying `request_id` stays reusable on an
     invalid `Start` frame and preserves its admission claim on an invalid
     post-`Start` frame), and `ForwardTcp` (sending a post-`Init` frame with an
     unknown field and asserting the client receives `INVALID_ARGUMENT`,
     `UNKNOWN_PROTOBUF_FIELD`, and the `BadRequest` violation rather than a
     silent relay close).
   - **Per-route frame-size boundaries**: Public routes reject frames above
     `MAX_GRPC_DECODE_SIZE` (`1 MiB`) with `RESOURCE_EXHAUSTED`, while strict
     validation on `SupervisorHost/Attach` accepts a valid frame above `1 MiB`
     within the configured host pool limit and returns `RESOURCE_EXHAUSTED` just
     above that limit.
   - **Persistence and RMW preservation**: `draft_chunk_record_from_parts` and
     stored policy loaders reject unknown restriction bytes before `prost`
     re-encodes them, while an unrelated update (such as status or labels) on an
     `N` gateway to a `Sandbox` containing an `N+1` `spec.policy` preserves the
     original `spec.policy` bytes unchanged in storage.
   - **Train selection CI**: An additive `proto/` PR passes when `train ==
     "none"` or `"minor"` and fails when `train == "patch"`.

## Risks

- **Skewed client requests fail fast instead of degrading silently.** A `0.N+1`
  CLI or SDK that populates a field introduced in `0.N+1` against a `0.N` (`>=
  X`) gateway receives `INVALID_ARGUMENT` (`UNKNOWN_PROTOBUF_FIELD`).
  *Mitigation:* `proto3` omits unset/default fields on the wire,
  `GetGatewayInfoResponse` surfaces `supported_policy_capabilities` for early
  CLI diagnostics, and failing fast prevents silent restriction loss.
- **Pre-`X` gateways in mixed deployments do not enforce wire scanning.** If an
  operator rolls out `X` alongside `< X` replicas or rolls back below `X`, `< X`
  replicas still use plain `prost` decoding. *Mitigation:* Document `X`
  explicitly as the boundary release, retain enum/setting guards for features
  that must be safe against `< X` replicas, and forbid rollback below `X` while
  post-`X` restricted policies exist.
- **Stored policy unavailability on unprepared rollback to `N >= X`.** Rolling
  gateways back from `N+1` to `N` while active policies use `N+1` fields causes
  `N` to refuse admission (`fail_closed` blocks new egress; `retain_last_valid`
  keeps the prior admitted revision, which may be broader than the rejected
  `N+1` revision). *Mitigation:* Document replacing `N+1` policies before
  rollback and alert on `openshell_server_stored_policy_unknown_fields_total`.
- **Whole-object `UpdateProviderRequest` round-trips during mixed HA rollouts.**
  In languages whose protobuf runtime retains unknown wire bytes (`Go`, `Python`,
  `C++`), an `N` client that reads a `Provider` with an `N+1` field from an
  upgraded replica and writes it back through an `N` replica mid-rollout
  receives `UNKNOWN_PROTOBUF_FIELD`. *Mitigation:* Hold off `N+1` writes until
  all gateway replicas finish rolling.

## Alternatives

### Feature markers in validated enums

Adding new values to an already-validated enum (such as `NetworkEnforcementMode`
in `#5996`) makes pre-`X` gateways reject marked policies on writes and stored
reads, and remains useful as a bridge while `< X` gateways are still supported.
Once all serving gateways run `>= X`, enum markers are unnecessary boilerplate
that leave unmarked raw-client calls unprotected.

### Configurable mode header (`strict`, `warn`, `ignore`)

Kubernetes (`KEP-2885`) defaulted `kube-apiserver` to `Warn` because `v1.23` had
eight years of YAML manifests relying on silent JSON pruning. OpenShell is
pre-`1.0` and uses typed gRPC stubs where unknown fields only arise from
version skew. Adding a 3-mode header now would require coordinated changes
across four SDKs, the CLI, warning headers, and `mutation_replay` v2 hashing
while leaving `warn` callers exposed to silent restriction loss.

### Remove all `"sandbox"`, `"peer"`, and `"supervisor"` exemptions during `0.x`

Enforcing `strict` on non-policy internal runtime and peer RPCs during `0.x`
would drop the exemption list immediately, but would force two-step minor
staging on internal `Peer*` and `Report*` messages during rapid `0.x` iteration
and clash with `0.x` collector TLS/header supervisor-first upgrade exceptions.
Overriding the exemption specifically for policy-bearing inputs
(`SubmitPolicyAnalysis`) closes the policy security gap while preserving `0.x`
runtime flexibility.

### Defer unknown-field validation until `1.0.0`

Structural changes like `openshell_sdk::raw` `#[non_exhaustive]` and two-step
internal staging can safely wait for `1.0.0`, but deferring ingress and
persistence-boundary validation leaves OpenShell exposed to silent policy
widening throughout `0.x` and delays establishing release `X` as the safe
rollback floor.

## Prior art

- **Kubernetes Server-Side Unknown Field Validation (`KEP-2885`) and
  Compatibility Versions (`KEP-4330`)**: `KEP-2885` introduced structural
  unknown-field rejection with `BadRequest` field violations; `KEP-4330` showed
  that mixed-version HA control planes require holding off `N+1` writes until
  all replicas roll rather than relying on `N` replicas to round-trip unknown
  fields blindly.
- **OpenShell policy capabilities and wire scanners
  (`crates/openshell-server/src/grpc/policy.rs`,
  `crates/openshell-server/src/persistence/legacy_time_wire.rs`,
  `crates/openshell-supervisor/src/otlp_relay/enrichment.rs`)**: OpenShell
  already re-validates stored policies on load
  (`validate_and_canonicalize_stored_policy`), gates supervisor delivery via
  `supported_capabilities`, and walks and splices raw protobuf wire tags with
  bounded depth and zero untrusted struct allocation.

## Open questions

- **Existing policy features in `supported_policy_capabilities`**: Should
  existing policy features (GraphQL `fields`, MCP `params`, and experimental
  Cedar) be advertised explicitly in `supported_policy_capabilities`, or should
  pre-`X` stable features be documented as the implicit baseline?
- **Declarative capability field options (`openshell.options.v1.capability`)**:
  Should a follow-up extend `proto/options.proto` with field/enum capability
  annotations so `supported_policy_capabilities` and supervisor
  `require_policy_capabilities` derive directly from `FILE_DESCRIPTOR_SET`
  instead of hand-maintained Rust checks?
- **Companion edit to [RFC 0014](../0014-release-stability/README.md)**: Should
  the Gateway-First upgrade order and patch-train protobuf freeze update
  `RFC 0014` in the same PR when this RFC is accepted, or land once `RFC 0014`
  exits `review`?
