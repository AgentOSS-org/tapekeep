---- MODULE TokenRevocationRace ----
EXTENDS Naturals, FiniteSets

(*
 * Models concurrent ingest batches from multiple collectors racing an operator's
 * atomic token revocation across separate HTTP admission and DB transaction commit steps.
 *
 * Maps directly to:
 *   - crates/tapekeep-server/src/lib.rs   (api_ingest_batch)
 *   - crates/tapekeep-store/src/sqlite.rs (ingest_batch tx-bound check + revoke_token)
 *   - crates/tapekeep-spool/src/lib.rs    (pause_auth preserves spool on 401/403)
 *
 * Broken-protocol control (TokenRevocationRace_broken.cfg):
 *   Setting ReverifyInsideDbTx = FALSE checks token revocation only at HTTP
 *   admission, allowing AdminRevoke to interleave before DbTxCommit and commit
 *   a batch from an already-revoked token.
 *)

CONSTANTS
    Tokens,
    ReverifyInsideDbTx

VARIABLES
    revoked,            \* Set of revoked tokens in DB
    clientSpool,        \* [Tokens -> Nat] unacknowledged chunks held on each collector
    clientPaused,       \* [Tokens -> BOOLEAN] true after 401/403 auth_paused
    admittedInFlight,   \* Set of tokens that passed HTTP admission middleware
    committedAfterRev,  \* Set of tokens that committed a batch AFTER revocation
    auditCommits,       \* Count of committed batch audits
    auditDenies,        \* Count of denied revoked batch audits
    auditRevokes        \* Count of revocation audits

vars == <<revoked, clientSpool, clientPaused, admittedInFlight, committedAfterRev, auditCommits, auditDenies, auditRevokes>>

TypeOK ==
    /\ revoked \subseteq Tokens
    /\ clientSpool \in [Tokens -> 0..2]
    /\ clientPaused \in [Tokens -> BOOLEAN]
    /\ admittedInFlight \subseteq Tokens
    /\ committedAfterRev \subseteq Tokens
    /\ auditCommits \in Nat
    /\ auditDenies \in Nat
    /\ auditRevokes \in Nat

Init ==
    /\ revoked = {}
    /\ clientSpool = [t \in Tokens |-> 1]
    /\ clientPaused = [t \in Tokens |-> FALSE]
    /\ admittedInFlight = {}
    /\ committedAfterRev = {}
    /\ auditCommits = 0
    /\ auditDenies = 0
    /\ auditRevokes = 0

\* Step 1: Collector sends batch and HTTP middleware checks revocation at admission time.
AdmitRequest(t) ==
    /\ clientSpool[t] > 0
    /\ clientPaused[t] = FALSE
    /\ t \notin admittedInFlight
    /\ t \notin revoked
    /\ admittedInFlight' = admittedInFlight \cup {t}
    /\ UNCHANGED <<revoked, clientSpool, clientPaused, committedAfterRev, auditCommits, auditDenies, auditRevokes>>

\* Admin atomically revokes token t inside DB transaction at any interleaving point.
AdminRevoke(t) ==
    /\ t \notin revoked
    /\ revoked' = revoked \cup {t}
    /\ auditRevokes' = auditRevokes + 1
    /\ UNCHANGED <<clientSpool, clientPaused, admittedInFlight, committedAfterRev, auditCommits, auditDenies>>

\* Step 2: Handler acquires DB write transaction.
\* With ReverifyInsideDbTx = TRUE, re-checks `t \notin revoked` inside BEGIN IMMEDIATE.
DbTxExecute(t) ==
    /\ t \in admittedInFlight
    /\ admittedInFlight' = admittedInFlight \ {t}
    /\ IF ReverifyInsideDbTx /\ (t \in revoked)
       THEN \* Denied 401 inside tx: audit denial, client enters auth_paused WITHOUT deleting spool!
            /\ auditDenies' = auditDenies + 1
            /\ clientPaused' = [clientPaused EXCEPT ![t] = TRUE]
            /\ UNCHANGED <<revoked, clientSpool, committedAfterRev, auditCommits, auditRevokes>>
       ELSE \* Committed in DB: ack deletes 1 chunk; if t was already revoked, record violation.
            /\ auditCommits' = auditCommits + 1
            /\ clientSpool' = [clientSpool EXCEPT ![t] = IF @ > 0 THEN @ - 1 ELSE 0]
            /\ committedAfterRev' = IF t \in revoked THEN committedAfterRev \cup {t} ELSE committedAfterRev
            /\ UNCHANGED <<revoked, clientPaused, auditDenies, auditRevokes>>

\* Collector attempts direct request after revocation (rejected 401 -> enters auth_paused, preserves spool).
RejectedAtAdmission(t) ==
    /\ clientSpool[t] > 0
    /\ clientPaused[t] = FALSE
    /\ t \in revoked
    /\ clientPaused' = [clientPaused EXCEPT ![t] = TRUE]
    /\ auditDenies' = auditDenies + 1
    /\ UNCHANGED <<revoked, clientSpool, admittedInFlight, committedAfterRev, auditCommits, auditRevokes>>

Next ==
    \E t \in Tokens :
        \/ AdmitRequest(t)
        \/ AdminRevoke(t)
        \/ DbTxExecute(t)
        \/ RejectedAtAdmission(t)

Spec == Init /\ [][Next]_vars

\* Core Safety Promises:
RevokedTokenNeverCommits ==
    committedAfterRev = {}

RevokedClientPreservesSpool ==
    \A t \in Tokens : clientPaused[t] => clientSpool[t] > 0

AuditTracksEveryRevocation ==
    auditRevokes = Cardinality(revoked)

====
