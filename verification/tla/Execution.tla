-------------------------- MODULE Execution --------------------------
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Primary, Watchdog, None, R0, R1
ASSUME Primary # Watchdog /\ None \notin {Primary, Watchdog}

Procs == {Primary, Watchdog}
CmdStates == {"Empty", "Prepared", "Durable", "Attempted",
              "Sent", "Unknown", "Confirmed", "Rejected",
              "Reconciled", "Abandoned"}
Reports == {"ack", "fill-a", "fill-b", "cancel-ack", "reject"}

VARIABLES cmd, walDurable, alive, crashed, now, leaseOwner, term,
          leaseUntil, guardOwner, guardTerm, sent, sendViolation,
          admissible, release, releaseReady, preparedRelease, activeOrder,
          exchangeOrder, fillApplied, reportSeen, cancelRequested

vars == <<cmd, walDurable, alive, crashed, now, leaseOwner, term,
         leaseUntil, guardOwner, guardTerm, sent, sendViolation,
         admissible, release, releaseReady, preparedRelease, activeOrder,
         exchangeOrder, fillApplied, reportSeen, cancelRequested>>

Init == /\ cmd = "Empty"
        /\ walDurable = FALSE
        /\ alive = TRUE
        /\ crashed = FALSE
        /\ now = 0
        /\ leaseOwner = Primary
        /\ term = 1
        /\ leaseUntil = 1
        /\ guardOwner = None
        /\ guardTerm = 0
        /\ sent = FALSE
        /\ sendViolation = FALSE
        /\ admissible = TRUE
        /\ release = R0
        /\ releaseReady = TRUE
        /\ preparedRelease = R0
        /\ activeOrder = FALSE
        /\ exchangeOrder = "None"
        /\ fillApplied = FALSE
        /\ reportSeen = {}
        /\ cancelRequested = FALSE

Prepare == /\ alive /\ cmd = "Empty"
          /\ cmd' = "Prepared"
          /\ preparedRelease' = release
          /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                           leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                           admissible, release, releaseReady, activeOrder,
                           exchangeOrder, fillApplied, reportSeen, cancelRequested>>

FsyncPrepared == /\ alive /\ cmd = "Prepared"
                 /\ cmd' = "Durable"
                 /\ walDurable' = TRUE
                /\ UNCHANGED <<alive, crashed, now, leaseOwner, term, leaseUntil,
                                 guardOwner, guardTerm, sent, sendViolation,
                                 admissible, release, releaseReady, preparedRelease,
                                 activeOrder, exchangeOrder, fillApplied, reportSeen,
                                 cancelRequested>>

FsyncAttempt == /\ alive /\ cmd = "Durable" /\ releaseReady
                /\ cmd' = "Attempted"
                /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                                 leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                 admissible, release, releaseReady, preparedRelease,
                                 activeOrder, exchangeOrder, fillApplied, reportSeen,
                                 cancelRequested>>

AdvanceTime == /\ now < 2
               /\ now' = now + 1
               /\ UNCHANGED <<cmd, walDurable, alive, crashed, leaseOwner, term,
                                leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                admissible, release, releaseReady, preparedRelease,
                                activeOrder, exchangeOrder, fillApplied, reportSeen,
                                cancelRequested>>

Takeover == /\ now >= leaseUntil /\ guardOwner = None /\ leaseOwner = Primary
            /\ leaseOwner' = Watchdog
            /\ term' = term + 1
            /\ leaseUntil' = now + 1
            /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, guardOwner,
                             guardTerm, sent, sendViolation, admissible, release,
                             releaseReady, preparedRelease, activeOrder, exchangeOrder,
                             fillApplied, reportSeen, cancelRequested>>

AcquireGuard(p) == /\ p \in Procs
                  /\ alive /\ leaseOwner = p /\ now < leaseUntil
                  /\ guardOwner = None
                  /\ guardOwner' = p
                  /\ guardTerm' = term
                  /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner,
                                   term, leaseUntil, sent, sendViolation, admissible,
                                   release, releaseReady, preparedRelease, activeOrder,
                                   exchangeOrder, fillApplied, reportSeen, cancelRequested>>

ReleaseGuard == /\ guardOwner \in Procs
               /\ guardOwner' = None
               /\ guardTerm' = 0
               /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner,
                                term, leaseUntil, sent, sendViolation, admissible,
                                release, releaseReady, preparedRelease, activeOrder,
                                exchangeOrder, fillApplied, reportSeen, cancelRequested>>

Authorized(p) == /\ alive /\ leaseOwner = p /\ guardOwner = p
                 /\ guardTerm = term /\ now < leaseUntil
Admissible == admissible /\ releaseReady /\ preparedRelease = release
Durable == walDurable /\ cmd = "Attempted"

NewRiskSend(p) == /\ p \in Procs
                  /\ p = Primary
                  /\ sent = FALSE /\ Durable
                  /\ Authorized(p) /\ Admissible
                  /\ sent' = TRUE
                  /\ cmd' = "Sent"
                  /\ exchangeOrder' = "Live"
                  /\ activeOrder' = TRUE
                  /\ sendViolation' = sendViolation \/
                      ~(Durable /\ Authorized(p) /\ Admissible)
                  /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner,
                                   term, leaseUntil, guardOwner, guardTerm, admissible,
                                   release, releaseReady, preparedRelease, fillApplied,
                                   reportSeen, cancelRequested>>

CrashBeforeFsync == /\ alive /\ cmd = "Prepared" /\ ~walDurable
                    /\ alive' = FALSE /\ crashed' = TRUE
                    /\ cmd' = "Abandoned"
                    /\ UNCHANGED <<walDurable, now, leaseOwner, term, leaseUntil,
                                     guardOwner, guardTerm, sent, sendViolation,
                                     admissible, release, releaseReady, preparedRelease,
                                     activeOrder, exchangeOrder, fillApplied, reportSeen,
                                     cancelRequested>>

CrashAfterPreparedFsync == /\ alive /\ cmd = "Durable" /\ walDurable
                           /\ alive' = FALSE /\ crashed' = TRUE
                           /\ cmd' = "Abandoned"
                           /\ UNCHANGED <<walDurable, now, leaseOwner, term, leaseUntil,
                                            guardOwner, guardTerm, sent, sendViolation,
                                            admissible, release, releaseReady, preparedRelease,
                                            activeOrder, exchangeOrder, fillApplied, reportSeen,
                                            cancelRequested>>

CrashAfterFsync == /\ alive /\ walDurable /\ cmd \in {"Attempted", "Sent"}
                   /\ alive' = FALSE /\ crashed' = TRUE
                   /\ cmd' = "Unknown"
                   /\ guardOwner' = None /\ guardTerm' = 0
                   /\ UNCHANGED <<walDurable, now, leaseOwner, term, leaseUntil,
                                    sent, sendViolation, admissible, release,
                                    releaseReady, preparedRelease, activeOrder,
                                    exchangeOrder, fillApplied, reportSeen, cancelRequested>>

Recover == /\ crashed /\ ~alive
          /\ alive' = TRUE /\ crashed' = FALSE
          /\ UNCHANGED <<cmd, walDurable, now, leaseOwner, term, leaseUntil,
                           guardOwner, guardTerm, sent, sendViolation, admissible,
                           release, releaseReady, preparedRelease, activeOrder,
                           exchangeOrder, fillApplied, reportSeen, cancelRequested>>

TimeoutUnknown == /\ alive /\ sent /\ cmd = "Sent"
                  /\ cmd' = "Unknown"
                  /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                                   leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                   admissible, release, releaseReady, preparedRelease,
                                   activeOrder, exchangeOrder, fillApplied, reportSeen,
                                   cancelRequested>>

Ack == /\ sent /\ "ack" \notin reportSeen
       /\ reportSeen' = reportSeen \/ {"ack"}
       /\ cmd' = IF cmd = "Unknown" \/ cmd = "Sent" THEN "Confirmed" ELSE cmd
       /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term, leaseUntil,
                        guardOwner, guardTerm, sent, sendViolation, admissible, release,
                        releaseReady, preparedRelease, activeOrder, exchangeOrder,
                        fillApplied, cancelRequested>>

FillReport(r) == /\ r \in {"fill-a", "fill-b"} /\ sent
                /\ r \notin reportSeen
                /\ reportSeen' = reportSeen \/ {r}
                /\ fillApplied' = TRUE
                /\ exchangeOrder' = "Filled"
                /\ activeOrder' = FALSE
                /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner, term,
                                 leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                 admissible, release, releaseReady, preparedRelease,
                                 cancelRequested>>

RequestCancel == /\ alive /\ activeOrder /\ ~cancelRequested
                 /\ cancelRequested' = TRUE
                 /\ exchangeOrder' = "CancelPending"
                 /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner, term,
                                  leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                  admissible, release, releaseReady, preparedRelease,
                                  activeOrder, fillApplied, reportSeen>>

CancelAck == /\ cancelRequested /\ "cancel-ack" \notin reportSeen
              /\ reportSeen' = reportSeen \/ {"cancel-ack"}
              /\ exchangeOrder' = IF fillApplied THEN "Filled" ELSE "Canceled"
              /\ activeOrder' = fillApplied
              /\ cmd' = IF cmd = "Unknown" THEN "Reconciled" ELSE cmd
              /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                               leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                               admissible, release, releaseReady, preparedRelease,
                               fillApplied, cancelRequested>>

DefinitiveReject == /\ sent /\ cmd \in {"Sent", "Unknown"}
                   /\ "reject" \notin reportSeen
                   /\ reportSeen' = reportSeen \/ {"reject"}
                   /\ cmd' = "Rejected"
                   /\ exchangeOrder' = "Rejected"
                   /\ activeOrder' = FALSE
                   /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                                    leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                                    admissible, release, releaseReady, preparedRelease,
                                    fillApplied, cancelRequested>>

Reconcile == /\ cmd \in {"Unknown", "Confirmed"} /\ reportSeen # {}
            /\ cmd' = "Reconciled"
            /\ UNCHANGED <<walDurable, alive, crashed, now, leaseOwner, term,
                             leaseUntil, guardOwner, guardTerm, sent, sendViolation,
                             admissible, release, releaseReady, preparedRelease, activeOrder,
                             exchangeOrder, fillApplied, reportSeen, cancelRequested>>

ReleaseUpdateStart == /\ releaseReady /\ releaseUpdatePossible
                     /\ releaseReady' = FALSE
                     /\ admissible' = FALSE
                     /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner,
                                      term, leaseUntil, guardOwner, guardTerm, sent,
                                      sendViolation, release, preparedRelease, activeOrder,
                                      exchangeOrder, fillApplied, reportSeen, cancelRequested>>

ReleaseUpdateFinish == /\ ~releaseReady
                      /\ release' = R1
                      /\ releaseReady' = TRUE
                      /\ admissible' = TRUE
                      /\ UNCHANGED <<cmd, walDurable, alive, crashed, now, leaseOwner,
                                       term, leaseUntil, guardOwner, guardTerm, sent,
                                       sendViolation, preparedRelease, activeOrder,
                                       exchangeOrder, fillApplied, reportSeen, cancelRequested>>

releaseUpdatePossible == release = R0

Next == \E p \in Procs: AcquireGuard(p) \/ NewRiskSend(p)
       \/ Prepare \/ FsyncPrepared \/ FsyncAttempt \/ AdvanceTime \/ Takeover \/ ReleaseGuard
       \/ CrashBeforeFsync \/ CrashAfterPreparedFsync \/ CrashAfterFsync \/ Recover \/ TimeoutUnknown
       \/ Ack \/ (\E r \in {"fill-a", "fill-b"}: FillReport(r))
       \/ RequestCancel \/ CancelAck \/ DefinitiveReject \/ Reconcile
       \/ ReleaseUpdateStart \/ ReleaseUpdateFinish

TypeOK == /\ cmd \in CmdStates
         /\ walDurable \in BOOLEAN /\ alive \in BOOLEAN /\ crashed \in BOOLEAN
         /\ now \in 0..2 /\ leaseOwner \in Procs /\ term \in Nat
         /\ leaseUntil \in 0..3 /\ guardOwner \in Procs \/ {None}
         /\ guardTerm \in Nat /\ sent \in BOOLEAN /\ sendViolation \in BOOLEAN
         /\ admissible \in BOOLEAN /\ release \in {R0, R1}
         /\ releaseReady \in BOOLEAN /\ preparedRelease \in {R0, R1}
         /\ activeOrder \in BOOLEAN
         /\ exchangeOrder \in {"None", "Live", "CancelPending", "Canceled", "Filled", "Rejected"}
         /\ fillApplied \in BOOLEAN /\ reportSeen \subseteq Reports
         /\ cancelRequested \in BOOLEAN

SendSafety == [] (sendViolation = FALSE)
NoSendBeforeDurable == [] (sent => walDurable)

Spec == Init /\ [][Next]_vars

=============================================================================
