# Ordered ExternalInput publications

The trusted ExternalInput launch binding advertises `externalInputOrderedBatch: 1`.
The existing single-item ExternalInput, exclusive admission, owner carries, Stop,
and processing-retry APIs retain their existing behavior. Unbound servers omit
this capability and reject the private requests.

`thread/externalInput/submitBatch` accepts version, ownerId, threadId,
runtimeGeneration, messages, triggerId (nullable), and optional notesAtStart.
Messages are 1–100 full envelopes with one binding and distinct identities,
with at most 1 MiB of serialized canonical envelopes. Exactly the trigger is
active; companions are passive. Without a trigger all members are passive and
admission never starts an idle turn. Startup-only publications cannot have a
trigger. Replies use the existing ExternalInputResponse with member statuses
in request order. Admission is not proof of reading.

`thread/externalInput/batchCapacity` takes the same four binding fields and
returns them with availableMembers (0–99) and availableBytes (0–1048576).
Pending passive notes and companions share the budget across publications.
The submit operation rechecks capacity atomically. Each request also has the
100-member and 1 MiB limits. Exact replay within the retention window below preserves the original admission
and consumes no additional capacity. Reordered, partial-overlap, changed-mode,
or changed-envelope replays fail without admitting any new member.

Earlier accepted notes precede later batches. Each batch is consumed as one
group in its supplied member order at a legal initial or drain boundary.
Startup-only notes cannot enter an intervening tool gap. The existing final
answer mailbox boundary excludes the entire group after it closes. An
after_turn trigger excludes the running turn at admission. Interruption,
exclusive admission, deferred compaction and automatic-turn gates still apply.
The frozen waiting deadline belongs to cutex; Native accepts no timestamp that
could reset it. Native only decides whether the current consumption boundary
is legal.

## Durable admission and receipts

### Bounded exact-replay window

Native retains full publication metadata for all accepted, uncommitted batches
and the most recent 64 committed batches, ordered by durable commit receipt
ordinal (not acceptance order, message ID or wall-clock time). Committing a new
batch evicts the oldest committed metadata when needed. Replays do not refresh
this window. Pending publications are never evicted by this limit.

Within the window, replay still requires full `known == batch` equality, including
member order, envelopes, trigger and mode. Outside the window, the original
individual context receipts remain queryable, but `submitBatch` rejects even an
identical resend as overlapping existing admission. It does not re-admit any
member or start a new turn. Callers must query the original member statuses;
they must not invent new identities to retry an uncertain old publication.

Recovery enforces the same window while validating all historical groups,
including evicted groups. It borrows old payloads from the loaded rollout and
clones only retained metadata. This bounds the additional committed-batch cache,
not the whole conversation, the receipt history, or the full-history integrity
scan. No ledger records are deleted and no persisted format changes.

Targeted Linux validation passed (2026-11-26): 46 external-input unit tests and
7 ordered-input integration tests, including:

- `ordered_recovery_bounds_committed_replays_but_keeps_pending_and_validates_expired_history`
- `committed_replay_window_expires_old_batches_without_readmission_before_and_after_restart`

OrderedBatchAccepted is model-invisible admission metadata. Its first member
identity names the immutable publication. It is flushed before acknowledging
admission. OrderedBatchCommitted is followed immediately by every existing
Commit/canonical-item pair in member order, with consecutive receipt ordinals
and one turn identity. This group is flushed before publishing individual
context receipts. Recovery refuses incomplete, reordered or unmarked groups;
it does not infer reading from a turn completing or a submit reply succeeding.

On reconnect or process recovery with the same trusted launch generation,
unconsumed publications retain acceptance order and capacity usage. A new
runtime generation without a durable maintenance checkpoint never dispatches an old unconsumed group or counts it
against new capacity. Status for that exact identity remains pending and held
with context_missing, without a receipt. A proven old receipt remains readable
on the same retained thread. A different thread supplies no proof.
The exact maintenance hold/release carry window and continuation ownership are
specified in maintenance-admission.md; they never rewrite the original identity.

Legacy single admissions remain volatile and write the same existing pairs.
New history facts are emitted only for submitBatch. Histories containing these
facts require a capable reader even after every publication has been consumed;
kit rollback compatibility must account for this. Forks validate the original
ledger then strip it, retaining canonical conversation items. Migration rejects
unfinished ordered publications as it rejects unfinished processing obligations.

Owner dismissal currently settles daemon source rows only. It sends no Native
discard record and cannot erase admission history or prove that it was unread.
Consequently an old-generation, accepted-but-unconsumed manifest continues to
block migration/rollback after daemon-local dismissal. A future explicit discard
or verified migration rule must resolve this; no receipt or settlement is inferred.
