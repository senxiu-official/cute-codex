# Maintenance admission (r297 implementation in progress)

Two launch-bound experimental methods share version=1, ownerId, threadId,
runtimeGeneration and operationId. operationId/requestId must be canonical lowercase,
non-nil UUID strings. Each request validates the current trusted launch generation;
durable ownership follows exact owner/thread across restart/upgrade.

`thread/externalInput/maintenanceGate` adds held and optional
abandonUnresolvedInterrupts (default false). Reply echoes binding and
operationId, plus held, changed, activeTurnId (nullable). Holding the current
operation is idempotent. Only its owner releases it. A released operation can
never hold again: historical hold/release replays return held=false/changed=false
and cannot alter a newer operation. A conflicting hold or unknown release is
-32011. This gate is independent of owner Stop/pause; release never resumes those.

`thread/externalInput/maintenanceInterrupt` adds requestId and exact turnId.
Reply echoes these plus phase, wasHalted, optional turnStatus.
Phases: interruptRequested, alreadyTerminal, terminalObserved, abandoned.
Statuses: completed, failed, interrupted. Only terminalObserved/interrupted
confirms a maintenance interruption. Persist the original request before any
cancellation. Exact retries never issue a second cancellation, including after
release or restart. Unconfirmed requests remain interruptRequested; restart is
not evidence of terminal completion. No request record plus wrong gate owner or
request identity conflict is -32011; unknown turn is -32004; unconfirmed initial
wait may use -32009. Bad arguments are -32602.

Capabilities: maintenanceAdmissionVersion=1 and maintenanceInterruptVersion=1,
advertised only once the bound implementation is available.

Required invariants: hold/checkpoint is serialized with idle reservation,
ExternalInput admission/consumption/claim, ordinary pending-input drain and
pending-work wake. Accepted but unconsumed ordinary steers and legacy/ordered
ExternalInput must survive. Preserve envelope IDs and generations; only exact
operation/owner/thread can carry them into a new launch generation. Inputs already
consumed by the model must never be reinjected; ambiguous in-flight disposition
must remain held and prohibit automatic continuation. Existing active turns may
finish, but no pending input is consumed while held. Same-thread restart recovery
must restore the gate before any queue pump. New history facts require an r297
reader and must be included in the kit rollback guard.


## Execution and continuation boundary

Before persisting an interrupt request, close the local tool admission boundary
only if no tracked call or provider-tool request remains. A reservation spans
checks for active terminal processes, code-mode cells, and approval/input prompts.
Failed checks return -32009 with data.maintenanceBlocker and drop the reservation;
no interrupt request is dispatched. Once the request is durable, new tools remain
refused until release. Provider requests offering server-side tools are conservatively
blockers for their entire request. Ordinary model requests may be cancelled; a
held gate prevents starting another model request. Maintenance cancellation does
not set the owner's global halt bit.

An owner Stop that wins cancellation does not confirm maintenance. A real terminal
event may reconcile a requested interrupt as alreadyTerminal/wasHalted=false;
replaying the request performs that reconciliation without cancelling again.
An inactive turn with no terminal history is refused before creating a request.
Release is refused while an existing request remains unresolved.

For a crash orphan with no terminal evidence, explicit owner recovery may release
with abandonUnresolvedInterrupts=true (valid only with held=false). Native requires
no active slot, finalizer, tool, provider request, background terminal or code-mode
cell, and no accepted continuation for the operation. It durably marks unresolved
requests abandoned/wasHalted=false/turnStatus=null before releasing. An abandoned
operation cannot accept a maintenance continuation. Ordinary timeout/restart
recovery must never set this flag automatically. Explicit owner halt/pause remains
independent of release, and this path does not claim that the old turn completed.
Unlike ordinary release, explicit abandonment does not wake queued ExternalInput
or mailbox work. A later owner action or independent new admission may wake work.

The existing submitBatch accepts optional maintenanceOperationId. Its maintenance
path validates the exact current held operation and accepts one service message:
source.id=cutex-maintenance, type=cutex.maintenance.continue.v1, delivery=after_turn,
triggerId equal to the canonical message UUID, and notesAtStart absent/false.
One operation accepts at most one exact continuation batch. Its operation binding
and ordered admission are one maintenance_continuation fact, so a torn write cannot
leave a separately accepted message without its ownership binding. New admission
requires no unresolved/abandoned interrupt, active turn, owner halt/pause or Plan mode. It appends
to the durable FIFO tail and does not notify idle or dispatch. Replays preserve
original membership and identity, including after release and same-thread restart.
The outer RPC uses the current generation; an exact known maintenance replay keeps
its original envelope generation. New admission still requires the current one.
Changing the operation, omitting it, or substituting another message is refused.
Committed continuations share the last-64-batch replay window documented in
ordered-external-input.md; expired replays never create another admission.
A single ordinary submit is volatile and is
refused while held; it cannot establish a stop-before-restart continuation receipt.

Checkpoint restore retains original generations. The latest checkpoint supplies
unconsumed pre-hold admissions; ordered facts accepted between each hold and its
matching release supply later admissions in ledger order. A batch accepted after
release cannot use that hold to cross generations. Already committed identical inputs are skipped.
Ordinary checkpoint inputs are claimed durably before recording and marked
recorded only after their recording barrier; an interrupted claim remains
uncertain and blocks automatic admission. Owner carries are separately encoded
and rebound to the restored owner input, never dispatched as independent mail.

## Durable facts and rollback guard

Record.version remains 1. Maintenance fact.phase values are maintenance_gate,
maintenance_input_claim, maintenance_input_recorded, maintenance_interrupt and
maintenance_continuation. The interrupt record also has the abandoned phase.
They are model-invisible and belong to the exact outer owner/thread binding.
Their appearance requires the new reader, including facts for completed/released
operations. Downgrade/rollback to an older reader must be rejected whenever any
of these facts exists; filtering only unresolved operations is insufficient.
Do not discard unknown facts using the ordinary tolerant rollout parser.

Compatibility pins (source identities, not the unchanged private version string):

- `74fd0556874e73909ec33dd856dc74c4da6c40c8` (frozen r69 base) and
  `28d1c66e994d38d866ae9e36d9572c982e6b9d90` (ordered input) understand none of
  the five maintenance fact kinds. Any one makes strict launch-bound resume fail.
- `6412f2164deedc22ff2e40b7e14b5d307fddb8f1` and
  `25fc5db7682f90021e240a750df51dc1e62cadb8` understand the first four kinds,
  but not maintenance_continuation or an abandoned interrupt. They also do not
  accept requested-to-alreadyTerminal reconciliation in the maintenance reducer.
  `ddda90d7eb3d7f96cd294e3db2f7ac45731d9857` is the minimum reader for these
  histories; the following documentation-only commit does not change this boundary.
- A released gate does not remove its facts. The kit must inspect retained thread
  history, including completed/released operations, before selecting a rollback
  target. Block rollback for any fact/transition that the target cannot read.
  Old tolerant unbound UI resume is not a safe workaround: it can ignore the hold,
  run a turn, then expose stale checkpoint input to a later upgrade. Do not permit
  such a resume or silently strip facts. Kit guard implementation belongs to
  continuation-audit and is not established by these Native tests.

Facts use append, flush and persist_for_read. A failed write remains ambiguous:
the recorder may persist buffered data later. The live runtime stays poisoned;
only strict reload establishes what was recorded. No local rollback is inferred.
Abandoned provider/finalization counters log their recovery requirement. Child
agent threads are separate sessions: their lifecycle is fenced by the host-wide
managed-subtree maintenance operation, not by this parent-thread gate.

Review fixes also validate checkpoint decoding before writing any fact, route
held-turn injection to recorded history, clear cancelled pre-write hook guards,
and preserve uncertainty after a recording write starts. Sampling rechecks under
the input fence after its model permit and waits again if a hold won that race.
Release wakes both ExternalInput and mailbox work subject to normal owner gates.
Review-fix Linux validation (2026-11-26): 19 maintenance unit tests, 14
owner-carries tests, 46 external-input unit tests, 7 ordered-input integration
tests and 5 maintenance restart integration tests passed (unit selections overlap).
Windows core/app-server all-target typechecking passed. Actual Windows test and
private-binary receipts are delivered separately; a typecheck is not restart proof.
Official stable/experimental generation, all four schema fixture checks and all
ten Python SDK generation contract tests passed. Changed text files are LF.
The results below describe earlier pins only. Windows power-loss/directory-fsync
fault injection remains outside this test set.

Private development validation (2026-11-26): Windows core/app-server all-targets
typecheck passed. Linux passed 11 maintenance unit tests, 9 owner-carries tests,
42 external-input unit tests, 2 maintenance restart tests and 6 ordered-input
integration tests (the unit selections overlap). Restart coverage includes held
FIFO input across generations and a long model request interrupted with accepted
ordinary steer and after-turn input preserved exactly once on the same thread.
Official stable/experimental protocol generation completed; all four schema
fixture checks and all ten Python SDK generation contract tests passed. Changed
text files retain LF line endings. No live deployment was changed.


A task removed from the active slot remains a maintenance blocker until its
asynchronous input/terminal cleanup finishes. Abandoned cleanup does not clear
that blocker. Likewise, a provider-tool request releases its execution reservation
only on a completed response; dropping the local future is not proof that remote
work stopped. Empty input boundaries and unbound sessions retain their existing
persistence behavior.

## Committed exclusive delegation checkpoints

An ordinary exclusive delegation may enter maintenance only after its original
input is durably committed. The volatile exclusive reservation retains the full
original envelope even after the pending entry is consumed. Under the existing
input-fence, runtime and active-turn locks, the gate requires an installed Regular
task; equal exclusive, active-slot and task turn IDs; the identical TurnState Arc;
and a recovered commit with the exact original envelope, owner/thread binding and
receipt turn ID. Recovery publishes this commit only after append, flush and the
read barrier. Any remaining exclusive-bound pending entry rejects the hold.
Uninstalled or uncommitted reservations, stop-answer turns and identity mismatches
remain refused. Tool, provider, approval and cleanup blockers are unchanged.

Abort drops only pending entries bound to the exclusive reservation, which this
gate requires to be absent. Ordinary pending passive/after-turn inputs remain in
the checkpoint; ordinary steers are snapshotted before their old queue is cleared.
Already committed passive notes remain in canonical history. A claimed trigger
becomes Held(RequestUncertain) on interruption: neither its receipt nor its
processing attempt is recreated by continuation. This is not a retry grant or a
claim that the cancelled model request completed. Unsupported native mailbox
payloads still fail checkpoint encoding rather than being silently dropped.

Validation for this extension: Windows core/app-server all-targets check passed;
Linux passed 13 maintenance unit tests, 12 exclusive regression tests (overlapping
selections), and all 3 maintenance restart integration tests. New test names:

- `maintenance_exclusive_requires_installed_exact_task_and_durable_binding`
- `maintenance_gate_refuses_uncommitted_exclusive_reservation`
- `committed_exclusive_maintenance_restart_preserves_passive_pending_and_steer_without_retry`

### Late context and recovery-option behavior

Late hook and client context that cannot enter a held or poisoned turn is recorded in history after releasing the runtime and active-turn locks. Goal-extension untrusted context uses the same history fallback while held, preserving its delivery deduplication. These writes do not acquire the maintenance input fence. Code-mode `notify` returns an error during a hold rather than queueing into the held turn.

`abandonUnresolvedInterrupts` suppresses automatic dispatch only when the operation actually has an abandoned interrupt. A clean release with that option still performs the normal pending-work wake. An exact retry of a durable InterruptRequested record may finish cancelling its still-live task; terminal-history reconciliation continues to avoid claiming owned-halt provenance.
