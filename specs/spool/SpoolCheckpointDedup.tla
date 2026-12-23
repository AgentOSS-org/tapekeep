---- MODULE SpoolCheckpointDedup ----
EXTENDS Naturals, FiniteSets, Sequences

(*
 * Models Tapekeep's crash-safe local tailer, bounded disk spool, at-least-once
 * HTTP upload over a lossy/duplicating network, and server idempotent commit.
 *
 * Maps directly to:
 *   - crates/tapekeep-harnesses/src/lib.rs  (tail_jsonl_file)
 *   - crates/tapekeep-spool/src/lib.rs      (enqueue_with_checkpoint, lease_next_ready, ack, recover_after_crash)
 *   - crates/tapekeep-store/src/sqlite.rs   (ingest_batch ON CONFLICT DO NOTHING)
 *
 * Broken-protocol control (SpoolCheckpointDedup_broken.cfg):
 *   Setting CommitSpoolBeforeCheckpoint = FALSE lets the collector advance its
 *   checkpoint before durably persisting the spool chunk, exposing a real
 *   crash-loss window caught by NoSilentLoss.
 *)

CONSTANTS
    MaxLines,
    MaxSpoolChunks,
    CommitSpoolBeforeCheckpoint

VARIABLES
    writtenLines,       \* Set of line IDs 1..writtenLines finalized on disk by harness
    cpLine,             \* Persisted checkpoint line number in client.db
    stagedLine,         \* 0 if none, else line ID staged in RAM after premature checkpoint
    spoolQueue,         \* Set of line IDs durably spooled on disk waiting for ack
    inFlightReqs,       \* Set of line IDs currently in transit to server
    inFlightAcks,       \* Set of line IDs whose 200 OK is in transit back to client
    serverCommitted,    \* Set of line IDs durably committed on server
    serverCommitCount   \* Function [1..MaxLines -> Nat] counting logical commits per line

vars == <<writtenLines, cpLine, stagedLine, spoolQueue, inFlightReqs, inFlightAcks, serverCommitted, serverCommitCount>>

LineIds == 1..MaxLines

TypeOK ==
    /\ writtenLines \in 0..MaxLines
    /\ cpLine \in 0..MaxLines
    /\ stagedLine \in 0..MaxLines
    /\ spoolQueue \subseteq LineIds
    /\ inFlightReqs \subseteq LineIds
    /\ inFlightAcks \subseteq LineIds
    /\ serverCommitted \subseteq LineIds
    /\ serverCommitCount \in [LineIds -> 0..2]

Init ==
    /\ writtenLines = 0
    /\ cpLine = 0
    /\ stagedLine = 0
    /\ spoolQueue = {}
    /\ inFlightReqs = {}
    /\ inFlightAcks = {}
    /\ serverCommitted = {}
    /\ serverCommitCount = [l \in LineIds |-> 0]

\* Harness appends a finalized newline-terminated event line to its JSONL file.
HarnessAppend ==
    /\ writtenLines < MaxLines
    /\ writtenLines' = writtenLines + 1
    /\ UNCHANGED <<cpLine, stagedLine, spoolQueue, inFlightReqs, inFlightAcks, serverCommitted, serverCommitCount>>

\* Correct atomic path (CommitSpoolBeforeCheckpoint = TRUE):
\* Write .zst + fsync + rename, then single SQLite tx commits spoolQueue + cpLine together.
CollectorAtomicSpoolAndCheckpoint ==
    /\ CommitSpoolBeforeCheckpoint = TRUE
    /\ cpLine < writtenLines
    /\ Cardinality(spoolQueue) < MaxSpoolChunks
    /\ LET nextLine == cpLine + 1 IN
       /\ spoolQueue' = spoolQueue \cup {nextLine}
       /\ cpLine' = nextLine
    /\ UNCHANGED <<writtenLines, stagedLine, inFlightReqs, inFlightAcks, serverCommitted, serverCommitCount>>

\* Broken non-atomic path (CommitSpoolBeforeCheckpoint = FALSE):
\* Step A advances checkpoint BEFORE persisting spool chunk to disk.
CollectorBrokenAdvanceCheckpoint ==
    /\ CommitSpoolBeforeCheckpoint = FALSE
    /\ stagedLine = 0
    /\ cpLine < writtenLines
    /\ Cardinality(spoolQueue) < MaxSpoolChunks
    /\ LET nextLine == cpLine + 1 IN
       /\ cpLine' = nextLine
       /\ stagedLine' = nextLine
    /\ UNCHANGED <<writtenLines, spoolQueue, inFlightReqs, inFlightAcks, serverCommitted, serverCommitCount>>

\* Step B finishes spool write only if collector does not crash after Step A.
CollectorBrokenFinishSpool ==
    /\ CommitSpoolBeforeCheckpoint = FALSE
    /\ stagedLine > 0
    /\ spoolQueue' = spoolQueue \cup {stagedLine}
    /\ stagedLine' = 0
    /\ UNCHANGED <<writtenLines, cpLine, inFlightReqs, inFlightAcks, serverCommitted, serverCommitCount>>

\* Collector sends (or retries) a durably spooled chunk over the network.
CollectorSend(l) ==
    /\ l \in spoolQueue
    /\ inFlightReqs' = inFlightReqs \cup {l}
    /\ UNCHANGED <<writtenLines, cpLine, stagedLine, spoolQueue, inFlightAcks, serverCommitted, serverCommitCount>>

\* Server receives a batch (possibly duplicated/replayed) and commits idempotently.
ServerCommitIdempotent(l) ==
    /\ l \in inFlightReqs
    /\ inFlightAcks' = inFlightAcks \cup {l}
    /\ IF l \in serverCommitted
       THEN UNCHANGED <<serverCommitted, serverCommitCount>>
       ELSE /\ serverCommitted' = serverCommitted \cup {l}
            /\ serverCommitCount' = [serverCommitCount EXCEPT ![l] = @ + 1]
    /\ UNCHANGED <<writtenLines, cpLine, stagedLine, spoolQueue, inFlightReqs>>

\* Collector receives 200 OK and deletes chunk from spool.
CollectorReceiveAck(l) ==
    /\ l \in inFlightAcks
    /\ l \in spoolQueue
    /\ spoolQueue' = spoolQueue \ {l}
    /\ inFlightAcks' = inFlightAcks \ {l}
    /\ UNCHANGED <<writtenLines, cpLine, stagedLine, inFlightReqs, serverCommitted, serverCommitCount>>

\* Network drops an in-flight request or ack (forces at-least-once retry).
NetworkDropReq(l) ==
    /\ l \in inFlightReqs
    /\ inFlightReqs' = inFlightReqs \ {l}
    /\ UNCHANGED <<writtenLines, cpLine, stagedLine, spoolQueue, inFlightAcks, serverCommitted, serverCommitCount>>

NetworkDropAck(l) ==
    /\ l \in inFlightAcks
    /\ inFlightAcks' = inFlightAcks \ {l}
    /\ UNCHANGED <<writtenLines, cpLine, stagedLine, spoolQueue, inFlightReqs, serverCommitted, serverCommitCount>>

\* Collector crashes and restarts: in-memory stagedLine and transient in-flight state vanish,
\* while durable SQLite checkpoint + spoolQueue survive intact.
CollectorCrashAndRecover ==
    /\ stagedLine' = 0
    /\ inFlightAcks' = {}
    /\ UNCHANGED <<writtenLines, cpLine, spoolQueue, inFlightReqs, serverCommitted, serverCommitCount>>

Next ==
    \/ HarnessAppend
    \/ CollectorAtomicSpoolAndCheckpoint
    \/ CollectorBrokenAdvanceCheckpoint
    \/ CollectorBrokenFinishSpool
    \/ \E l \in LineIds :
        \/ CollectorSend(l)
        \/ ServerCommitIdempotent(l)
        \/ CollectorReceiveAck(l)
        \/ NetworkDropReq(l)
        \/ NetworkDropAck(l)
    \/ CollectorCrashAndRecover

Spec == Init /\ [][Next]_vars

\* Core Safety Promises:
\* 1. Every line covered by the persisted checkpoint is durably in spoolQueue or serverCommitted.
NoSilentLoss ==
    \A l \in LineIds : (l <= cpLine) => (l \in spoolQueue \/ l \in serverCommitted)

\* 2. Despite arbitrary retries and replays, each line commits at most once logically.
NoDuplicateCommit ==
    \A l \in LineIds : serverCommitCount[l] <= 1

\* 3. Spool disk usage never exceeds configured cap (backpressure-pause).
SpoolBounded ==
    Cardinality(spoolQueue) <= MaxSpoolChunks

====
