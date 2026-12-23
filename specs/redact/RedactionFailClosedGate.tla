---- MODULE RedactionFailClosedGate ----
EXTENDS Naturals, FiniteSets

(*
 * Models Tapekeep's fail-closed client redaction pipeline racing concurrent
 * custom policy reloads (valid vs broken regex) and server-side proof admission.
 *
 * Maps directly to:
 *   - crates/tapekeep-redact/src/lib.rs (Redactor::compile, scrub_batch, server_canary_scan)
 *   - crates/tapekeep-spool/src/lib.rs  (enqueue_with_checkpoint UnredactedBatchRefused)
 *   - crates/tapekeep-store/src/sqlite.rs (ingest_batch validation + canary check)
 *
 * Broken-protocol control (RedactionFailClosedGate_broken.cfg):
 *   Setting FailClosedOnCompileErr = FALSE lets a broken regex reload fall back
 *   to unscrubbed passthrough, allowing a raw secret into spool and server.
 *)

CONSTANTS
    MaxEvents,
    FailClosedOnCompileErr

VARIABLES
    policyState,        \* "valid" | "invalid"
    nextEventId,        \* 1..(MaxEvents+1)
    spool,              \* Set of records [id, hasRawSecret, proofValid]
    serverCommitted     \* Set of records committed on server

vars == <<policyState, nextEventId, spool, serverCommitted>>

EventRecs == [id: 1..MaxEvents, hasRawSecret: BOOLEAN, proofValid: BOOLEAN]

TypeOK ==
    /\ policyState \in {"valid", "invalid"}
    /\ nextEventId \in 1..(MaxEvents + 1)
    /\ spool \subseteq EventRecs
    /\ serverCommitted \subseteq EventRecs

Init ==
    /\ policyState = "valid"
    /\ nextEventId = 1
    /\ spool = {}
    /\ serverCommitted = {}

ReloadValidPolicy ==
    /\ policyState' = "valid"
    /\ UNCHANGED <<nextEventId, spool, serverCommitted>>

ReloadBrokenPolicy ==
    /\ policyState' = "invalid"
    /\ UNCHANGED <<nextEventId, spool, serverCommitted>>

\* Collector observes an event containing a secret (hasSecret = TRUE or FALSE).
CaptureEvent(hasSecret) ==
    /\ nextEventId <= MaxEvents
    /\ IF policyState = "valid"
       THEN \* Deterministic 2-pass scrubber strips any secret and stamps proofValid = TRUE
            /\ spool' = spool \cup {[id |-> nextEventId, hasRawSecret |-> FALSE, proofValid |-> TRUE]}
            /\ nextEventId' = nextEventId + 1
            /\ UNCHANGED <<policyState, serverCommitted>>
       ELSE IF FailClosedOnCompileErr
            THEN \* Fail-closed: halt capture completely while policy is invalid
                 FALSE
            ELSE \* Broken passthrough fallback: raw secret leaks into spool!
                 /\ spool' = spool \cup {[id |-> nextEventId, hasRawSecret |-> hasSecret, proofValid |-> FALSE]}
                 /\ nextEventId' = nextEventId + 1
                 /\ UNCHANGED <<policyState, serverCommitted>>

\* Server validates redaction_proof and commits only verified records.
ServerIngest ==
    \E rec \in spool :
        /\ rec.proofValid = TRUE
        /\ serverCommitted' = serverCommitted \cup {rec}
        /\ spool' = spool \ {rec}
        /\ UNCHANGED <<policyState, nextEventId>>

\* Server rejects unproven batch with 422 (quarantines it).
ServerRejectUnproven ==
    \E rec \in spool :
        /\ rec.proofValid = FALSE
        /\ spool' = spool \ {rec}
        /\ UNCHANGED <<policyState, nextEventId, serverCommitted>>

Next ==
    \/ ReloadValidPolicy
    \/ ReloadBrokenPolicy
    \/ \E s \in BOOLEAN : CaptureEvent(s)
    \/ ServerIngest
    \/ ServerRejectUnproven

Spec == Init /\ [][Next]_vars

\* Core Safety Promises:
NoRawSecretInSpoolOrServer ==
    /\ \A r \in spool : r.hasRawSecret = FALSE
    /\ \A r \in serverCommitted : r.hasRawSecret = FALSE

ServerNeverCommitsUnproven ==
    \A r \in serverCommitted : r.proofValid = TRUE

====
