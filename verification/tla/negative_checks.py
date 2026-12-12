#!/usr/bin/env python3
"""Require rejection of deliberately invalid real trace edits and model mutations.

Run after recording all trace suites. These checks fail if a checker/model fault
lets an invalid behavior pass. They do not manufacture accepted evidence.
"""
import argparse
import copy
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import trace_check

HERE = Path(__file__).resolve().parent


def require_rejected(trace, mutate, label, tlc):
    bad = copy.deepcopy(trace)
    mutate(bad["events"])
    with tempfile.TemporaryDirectory(prefix="bad-trace-") as directory:
        path = Path(directory) / "trace.json"
        path.write_text(json.dumps(bad))
        _, verdict, detail = trace_check.check(str(path), tlc, None)
        if verdict not in {"REJECTED", "SAFETY"}:
            raise AssertionError(f"{label}: expected rejection, got {verdict}: {detail}")
    print(f"REJECTED mutation: {label}")


def require_accepted(trace, mutate, label, tlc):
    """The baseline of a control: a mutation that must still replay."""
    good = copy.deepcopy(trace)
    mutate(good["events"])
    with tempfile.TemporaryDirectory(prefix="good-trace-") as directory:
        path = Path(directory) / "trace.json"
        path.write_text(json.dumps(good))
        _, verdict, detail = trace_check.check(str(path), tlc, None)
        if verdict != "ACCEPTED":
            raise AssertionError(f"{label}: expected acceptance, got {verdict}: {detail}")
    print(f"ACCEPTED baseline: {label}")


def move_resume_early(events):
    resume = next(i for i, e in enumerate(events) if e["a"] == "CResume")
    stop = next(i for i, e in enumerate(events) if e["a"] == "CStop")
    events.insert(stop, events.pop(resume))


def wrong_selection(events):
    event = next(e for e in events if e["a"] == "CSelect")
    event["n"] = 2 if event["n"] == 1 else 1


def remove_descendant_done(events):
    attach = next(e for e in events if e["a"] == "TAttach")
    events.pop(next(i for i, e in enumerate(events) if e["a"] == "TDone" and e["node"] == attach["peer"]))


def false_propagation(events):
    next(e for e in events if e["a"] == "TPropagate")["cancelled"] = False


def unsafe_final_event(trace, tlc):
    # A deliberate model mutation admits a start after Close. Both Safety and
    # TraceIncomplete fail on the same final event: Safety must take precedence.
    original = trace_check.generate
    def mutated_generate(tape, work):
        original(tape, work)
        cfg = Path(work) / "TraceRun.cfg"
        cfg.write_text(cfg.read_text().replace('Fault = "None"', 'Fault = "Closed"'))
    bad = copy.deepcopy(trace)
    begin = next(e for e in bad["events"] if e["a"] == "CBegin")
    bad["events"] = [{"a":"CClose","c":0,"x":"","n":0,"r":0}, begin]
    trace_check.generate = mutated_generate
    try:
        with tempfile.TemporaryDirectory(prefix="unsafe-completion-") as directory:
            path = Path(directory) / "trace.json"
            path.write_text(json.dumps(bad))
            _, verdict, detail = trace_check.check(str(path), tlc, None)
            if verdict != "SAFETY":
                raise AssertionError(f"unsafe final event accepted/misclassified: {verdict}: {detail}")
    finally:
        trace_check.generate = original
    print("SAFETY before completion: invalid final event")


def model_fault(module, fault, tlc, temporal=False, invariant="Safety", drop=()):
    """Run MODULE with Fault = FAULT and require a counterexample: a violated
    INVARIANT, or (temporal) a liveness violation. DROP lists invariants removed
    from the cfg first, so a fault that also breaks one of them still reaches
    the temporal check."""
    with tempfile.TemporaryDirectory(prefix="bad-model-") as directory:
        work = Path(directory)
        for source in HERE.glob("*.tla"):
            shutil.copyfile(source, work / source.name)  # writable copy (sources may be read-only)
        cfg = (HERE / f"{module}.cfg").read_text().replace('Fault = "None"', f'Fault = "{fault}"')
        for name in drop:
            cfg = cfg.replace(f"INVARIANT {name}\n", "")
        (work / f"{module}.cfg").write_text(cfg)
        result = subprocess.run(shlex.split(tlc) + ["-workers", "1", "-deadlock", "-cleanup", module],
                                cwd=work, capture_output=True, text=True)
        log = result.stdout + result.stderr
        expected = "Temporal properties were violated" if temporal else f"Invariant {invariant} is violated"
        if expected not in log:
            raise AssertionError(f"{module}/{fault}: no expected counterexample\n{log}")
    print(f"COUNTEREXAMPLE model: {module}/{fault}" + ("" if temporal else f" ({invariant})"))


def named_fault(module, fault, invariant, tlc):
    """Run MODULE (safety only) with Fault = FAULT, checking TypeOK and the
    single named INVARIANT, and require that invariant to be violated. This
    shows the mutation breaks the property it targets, not just Safety."""
    with tempfile.TemporaryDirectory(prefix="bad-model-") as directory:
        work = Path(directory)
        for source in HERE.glob("*.tla"):
            shutil.copyfile(source, work / source.name)  # writable copy (sources may be read-only)
        lines = []
        for line in (HERE / f"{module}.cfg").read_text().splitlines():
            if line.startswith("PROPERTY"):
                continue
            if line.startswith("SPECIFICATION"):
                line = "SPECIFICATION Spec"
            if line.startswith("INVARIANT"):
                line = f"INVARIANT TypeOK\nINVARIANT {invariant}"
            lines.append(line.replace('Fault = "None"', f'Fault = "{fault}"'))
        (work / f"{module}.cfg").write_text("\n".join(lines) + "\n")
        result = subprocess.run(shlex.split(tlc) + ["-workers", "1", "-deadlock", "-cleanup", module],
                                cwd=work, capture_output=True, text=True)
        log = result.stdout + result.stderr
        if f"Invariant {invariant} is violated" not in log:
            raise AssertionError(f"{module}/{fault}: {invariant} not violated\n{log}")
    print(f"COUNTEREXAMPLE model: {module}/{fault} ({invariant})")


def spec_mutation(module, spec, label, pattern, replacement, prop, tlc):
    """Run MODULE with one guard of SPEC rewritten (for models without a
    Fault constant), checking TypeOK and the single action property PROP,
    and require PROP to be violated."""
    import re
    with tempfile.TemporaryDirectory(prefix="bad-spec-") as directory:
        work = Path(directory)
        for source in HERE.glob("*.tla"):
            shutil.copyfile(source, work / source.name)  # writable copy (sources may be read-only)
        text = (work / spec).read_text()
        mutated, count = re.subn(pattern, replacement, text, flags=re.S)
        if count != 1:
            raise AssertionError(f"{spec}/{label}: mutation did not apply")
        (work / spec).write_text(mutated)
        lines = []
        # Keep SPECIFICATION, CONSTANTS and CONSTRAINT (which precede the
        # checked invariants and properties in the cfg).
        for line in (HERE / f"{module}.cfg").read_text().splitlines():
            if line.startswith(("INVARIANT", "PROPERT")):
                break
            lines.append(line)
        lines += ["INVARIANT TypeOK", f"PROPERTY {prop}"]
        (work / f"{module}.cfg").write_text("\n".join(lines) + "\n")
        result = subprocess.run(shlex.split(tlc) + ["-workers", "1", "-deadlock", "-cleanup", module],
                                cwd=work, capture_output=True, text=True)
        log = result.stdout + result.stderr
        if f"property {prop} is violated" not in log:
            raise AssertionError(f"{spec}/{label}: {prop} not violated\n{log}")
    print(f"COUNTEREXAMPLE model: {spec}/{label} ({prop})")


# S1 (otp-exit-signals.md): v0.7's startup behaviours against Supervision.tla,
# which has no Fault constant: (label, pattern, replacement).
SUPERVISION_S1_CONTROLS = [
    # v0.7 retried a failed first start of a Permanent/Transient child.
    ("FirstStartRetry",
     r'    init /\\ \(Restarts\(m, r\) \\/ \(~ready /\\ m # "Temporary"\)\)',
     r'    Restarts(m, r) \\/ (~ready /\\ init /\\ m # "Temporary")'),
    # v0.7 decided at once on a ready child's exit during the initial start.
    ("NoDeferral",
     r'(Decide\(c\) ==\s*/\\ pc\[c\] = "decide")\s*/\\ ~\(open /\\ ~sready /\\ readyGen\[c\]\)',
     r'\1'),
]

def source_fault(module, source, old, new, invariant, tlc):
    """Run MODULE (safety only: TypeOK and INVARIANT) with OLD replaced by NEW
    in SOURCE, for models without a Fault constant, and require INVARIANT to
    be violated."""
    with tempfile.TemporaryDirectory(prefix="bad-model-") as directory:
        work = Path(directory)
        for path in HERE.glob("*.tla"):
            shutil.copy(path, work)
        target = work / source
        text = target.read_text()
        if text.count(old) != 1:
            raise AssertionError(f"{source}: mutation anchor {old!r} not found exactly once")
        # Copies from the Nix store are read-only.
        target.chmod(0o644)
        target.write_text(text.replace(old, new))
        lines = []
        properties = False
        for line in (HERE / f"{module}.cfg").read_text().splitlines():
            if line.startswith("PROPERT"):
                properties = True
                continue
            if properties and line.startswith((" ", "\t")):
                continue
            properties = False
            if line.startswith("INVARIANT"):
                line = f"INVARIANT TypeOK\nINVARIANT {invariant}"
            lines.append(line)
        (work / f"{module}.cfg").write_text("\n".join(lines) + "\n")
        result = subprocess.run(shlex.split(tlc) + ["-workers", "1", "-deadlock", "-cleanup", module],
                                cwd=work, capture_output=True, text=True)
        log = result.stdout + result.stderr
        if f"Invariant {invariant} is violated" not in log:
            raise AssertionError(f"{module}/{source} mutation: {invariant} not violated\n{log}")
    print(f"COUNTEREXAMPLE model: {module}/{source} mutation ({invariant})")


# Rank 11 design models: (module, fault, invariant it must violate).
def named_temporal(module, fault, prop, tlc, constants=None):
    """Run MODULE with Fault = FAULT, TypeOK and the single temporal property
    PROP, and require a liveness counterexample for exactly that property.
    CONSTANTS overrides constant values (a smaller instance keeps the
    single-worker liveness check fast)."""
    constants = constants or {}
    with tempfile.TemporaryDirectory(prefix="bad-model-") as directory:
        work = Path(directory)
        for source in HERE.glob("*.tla"):
            shutil.copyfile(source, work / source.name)  # writable copy (sources may be read-only)
        lines = []
        for line in (HERE / f"{module}.cfg").read_text().splitlines():
            if line.startswith(("PROPERTY", "INVARIANT")):
                continue
            name = line.strip().split(" ")[0]
            if name in constants:
                line = f"    {name} = {constants[name]}"
            lines.append(line.replace('Fault = "None"', f'Fault = "{fault}"'))
        lines += ["INVARIANT TypeOK", f"PROPERTY {prop}"]
        (work / f"{module}.cfg").write_text("\n".join(lines) + "\n")
        result = subprocess.run(shlex.split(tlc) + ["-workers", "1", "-deadlock", "-cleanup", module],
                                cwd=work, capture_output=True, text=True)
        log = result.stdout + result.stderr
        if "Temporal properties were violated" not in log:
            raise AssertionError(f"{module}/{fault}: {prop} not violated\n{log}")
    print(f"COUNTEREXAMPLE model: {module}/{fault} ({prop})")


# Base actor lifecycle (docs/design/otp-exit-signals.md): the v0.7 exit-signal
# behaviours and the PR #182/#185 bugs, each against the invariant it breaks.
LIFECYCLE_CONTROLS = [
    ("MCLifecycle", "DirectStop", "TrapRespected"),
    ("MCLifecycle", "DirectStop", "NormalSignalIgnored"),
    ("MCLifecycle", "KillAsKill", "KilledFromKill"),
    ("MCLifecycle", "KillNoSupersede", "KilledFromKill"),
    ("MCLifecycleFence", "NoUnlinkFence", "CancelFenced"),
    ("MCLifecycleFence", "NoDemonitorFence", "CancelFenced"),
    ("MCLifecycleFence", "NoDemonitorFlush", "CancelFenced"),
    ("MCLifecycle", "EarlyStopped", "StoppedAtDeath"),
    ("MCLifecycle", "PanicOverKill", "KilledFromKill"),
    ("MCLifecycle", "DropKeepsNormal", "RuntimeDropReason"),
    ("MCLifecycle", "AlwaysHook", "SkipHook"),
    ("MCLifecycle", "LateSignalIgnored", "LateSignalWins"),
    ("MCLifecycle", "LateRealReason", "NoProcIffLate"),
    ("MCLifecycle", "Retain182", "NoOrphanRequest"),
    ("MCLifecycle", "Dispatch185", "NoDispatchAfterStop"),
    ("MCLifecycle", "DropQueued", "NoOrphanRequest"),
    ("MCLifecycle", "EarlyNotify", "ExitAfterMessages"),
    ("MCLifecycle", "SplitDeathPoint", "NoEdgeToDead"),
    ("MCLifecycle", "PublishBeforeDischarge", "AnsweredBeforePublish"),
    ("MCLifecycle", "NoSignalFence", "SignalsBeforeDeath"),
]

# Liveness controls run on a smaller instance of MCLifecycleLive.
LIFECYCLE_TEMPORAL_CONTROLS = [
    ("ParentAsExit", "ShutdownEndsChild"),
    ("SplitDeathPoint", "DownDelivered"),
]
LIFECYCLE_SMALL = {"Reqs": "{}", "MaxSignals": "0", "DropEnabled": "FALSE"}

DEFERRED_CONTROLS = [
    ("MCReplyTimer", "ClearLate", "NoLostRearm"),
    ("MCReplyTimer", "ForgetFlag", "NoLostRearm"),
    ("MCDeferredReplies", "NoAutoReply", "NoOrphan"),
    ("MCDeferredReplies", "NoAtomicExpiry", "AtMostOneDischarge"),
    ("MCDeferredReplies", "LateSuccess", "NoSuccessAfterDeadline"),
    ("MCDeferredReplies", "LoopDeadline", "TimelyExpiry"),
    ("MCDeferredReplies", "Lengthen", "DeadlineWithinCaller"),
    ("MCDeferredReplies", "Unbounded", "BoundedA"),
    ("MCDeferredReplies", "NoDestAdmission", "BoundedB"),
    ("MCDeferredReplies", "ExitStateOnly", "NoOrphan"),
    ("MCDeferredReplies", "UnwindDropped", "PanicStopped"),
    ("MCDeferredReplies", "ShareRunning", "BoundedA"),
    ("MCDeferredReplies", "AttachClosed", "BoundedA"),
    ("MCDeferredReplies", "LeakDownstream", "DownstreamOwned"),
    ("MCDeferredReplies", "EarlyClose", "NoEarlyClose"),
    ("MCDeferredReplies", "EarlyStopped", "StoppedAtDeath"),
    ("MCDeferredReplies", "NoReplyFence", "NoReplyAfterDeath"),
    ("MCDeferredReplies", "CallbackBeforeDischarge", "WokenAfterDischarge"),
    ("MCDeferredReplies", "InlineDisposal", "TimelyExpiry"),
    ("MCDisposal", "InlineDisposal", "TimelyExpiry"),
    ("MCDisposal", "WakeBeforeTransition", "WakeAfterTransition"),
    ("MCDisposal", "DropWhileHeld", "NoDropWhileHeld"),
    ("MCDisposal", "BatchSerial", "TimelyWake"),
    ("MCDisposal", "NoStartOnTake", "TimelyWake"),
    ("MCDeferredJobs", "NoInstanceCheck", "NoLateResult"),
    ("MCDeferredJobs", "NoCancelFence", "NoStaleAfterCancel"),
    ("MCDeferredJobs", "DoubleTerminal", "AtMostOneTerminal"),
    ("MCDeferredJobs", "ReleaseOnTimeout", "PermitsBounded"),
    ("MCDeferredJobs", "KeyNoCancel", "OneLivePerKey"),
    ("MCDeferredJobs", "ReplacePendingOnly", "NoStaleKeyed"),
    ("MCDeferredJobsEmits", "NoCancelFence", "NoStaleAfterCancel"),
    ("MCDeferredJobsEmits", "EmitAfterTerminal", "TerminalLast"),
    ("MCDeferredJobsEmits", "NoEmitCredit", "EmitCreditsBounded"),
    ("MCDeferredJobsHeld", "EarlyCredit", "HeldCounted"),
    ("MCDeferredJobsHeld", "HeldDeadlineLost", "DeadlineArmedWhileHeld"),
    ("MCDeferredJobsHeld", "ExitKeepsHeld", "ExitCancelsJobs"),
    ("MCDeferredJobsEmitRace", "ReopenAfterRelease", "ReleasedHasNoScheduled"),
    ("MCDeferredJobs", "NoAdmissionFence", "ExitCancelsJobs"),
]

# Unified start (docs/design/unified-start.md): each mutation of the start
# protocol against the invariant it breaks.
START_CONTROLS = [
    ("MCStart", "NoInherit", "InheritedPlacement"),
    ("MCStart", "LinkAfterStarted", "LinkBeforeStarted"),
    ("MCStart", "LinkCheckLate", "EdgeOnlyToRunningParent"),
    ("MCStartNames", "DoubleRegister", "NameUnique"),
    ("MCStartNames", "UnregisterAtDeath", "NameKeptWhileLive"),
    ("MCStartNames", "UnregisterAtDeath", "NoOverlapOnReuse"),
    ("MCStartNames", "LateUnregister", "NameFreeBeforeObservation"),
    ("MCStartNames", "SplitCommit", "AbortInvisible"),
    ("MCStart", "EarlyFailAck", "FailureAfterPublication"),
    ("MCStart", "EarlyPending", "PendingOnlyAfterDeadline"),
    ("MCStart", "AckBeforeStarted", "ResultMatchesCommit"),
    ("MCStart", "ErrorAsOk", "ResultMatchesCommit"),
    ("MCStart", "AnswerReadyAsFailure", "ReadyIsFinal"),
    ("MCStart", "MarkKeptAfterReady", "NoLostNotice"),
    ("MCStart", "NoMonitorFlush", "FailureFlushed"),
    ("MCStart", "NoLinkFlush", "FailureFlushed"),
    ("MCStart", "NoParentKillOnFailure", "FailureEndsNonTrappingParent"),
    ("MCStart", "KillOnNormalFailure", "NormalFailureSparesParent"),
    ("MCStart", "AbandonDropsNotice", "AbandonedNoticeDelivered"),
    ("MCStart", "DoubleNotice", "NoticeOnce"),
    ("MCStartTimeout", "RewriteCommit", "CommitImmutable"),
    ("MCStartTimeout", "TimerIgnoresCommit", "TimeoutNeverKillsReady"),
    ("MCStartTimeout", "KillBeforeUnlink", "TimeoutContained"),
    ("MCStartTimeout", "ReadyAfterClose", "ReadyOnlyWhileOpen"),
    ("MCStartTimeout", "SkipEscalation", "KillBeforeDIsKilled"),
    ("MCStartTimeout", "SplitResolutionD", "IgnoredExitsNormal"),
    ("MCStartTimeout", "AdminStopFailsInit", "ReadyReturnCommitsReady"),
    ("MCStartCap", "AdmitClosed", "AdmittedOnlyOpen"),
    ("MCStartCap", "IgnoreCap", "CapacityRespected"),
    ("MCStartCap", "EarlySlotRelease", "SlotHeldUntilReleased"),
    ("MCStartContinue", "ContinueQueued", "ContinueFirst"),
    ("MCStartScope", "EarlyGenDone", "GenDoneMeansOwnedDone"),
    ("MCStartScope", "GenDoneAtParentD", "GenDoneMeansOwnedDone"),
    ("MCStartScope", "GenDoneIgnoresWork", "GenDoneMeansOwnedDone"),
    ("MCStartScope", "NoScopeKill", "DeadlineKillsAllOwned"),
    ("MCStartScope", "OwnerUnchecked", "OwnedOnlyWhileOwnerOpen"),
    ("MCStartScope", "ParentExitClosesOwner", "OwnerRefusalOnlyOnShutdown"),
    ("MCStartScope", "ParentSlotAtD", "ParentSlotHeld"),
]
START_TEMPORAL_CONTROLS = [
    ("MCStartLive", "DropHeld", "ParentExitReachesChild"),
    ("MCStartLive", "NoAnswerIgnore", "StartAnswered"),
    ("MCStartScope", "NoPoliteStop", "OwnedScopeFinishes"),
]


def start_controls(tlc):
    for module, fault, invariant in START_CONTROLS:
        named_fault(module, fault, invariant, tlc)
    for module, fault, prop in START_TEMPORAL_CONTROLS:
        named_temporal(module, fault, prop, tlc)


def start_trace_controls(traces, tlc):
    """Edits of recorded unified-start traces that Start.tla must reject
    (design 16.2): each reintroduces a bug the start protocol excludes."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "start-v1"}

    def at(events, action, x=None, after=0, nth=1):
        hits = [i for i, e in enumerate(events)
                if i >= after and e["a"] == action and (x is None or e["x"] == x)]
        return hits[nth - 1]

    def move(events, src, dst):
        events.insert(dst, events.pop(src))

    def commit_after_started(events):
        move(events, at(events, "SCommit"), at(events, "SStartedBegin"))
    require_rejected(by_name["start_link_ready_then_stop"], commit_after_started,
                     "edge committed after started() began", tlc)

    def overlapping_names(events):
        refused = events[at(events, "SRefuse", "already")]
        refused["a"], refused["x"] = "SCommit", "U"
    require_rejected(by_name["start_named_start_clash_and_release"], overlapping_names,
                     "two children hold one name", tlc)

    def release_after_competitor(events):
        release = at(events, "SReleaseName")
        competitor = at(events, "SCommit", after=release, nth=1)
        move(events, release, competitor)
    require_rejected(by_name["start_named_start_clash_and_release"], release_after_competitor,
                     "name released after a competing commit of it", tlc)

    def slot_before_publish(events):
        move(events, at(events, "SReleaseSlot"), at(events, "SPublish"))
    require_rejected(by_name["start_inherited_thread_group_capacity"], slot_before_publish,
                     "slot released before publication", tlc)

    def notice_without_delivery(events):
        c = events[at(events, "SAnswer")]["c"]
        events.append({"a": "PNotice", "c": c, "x": "monitor", "y": "", "z": "Normal", "f": False})
    require_rejected(by_name["start_monitor_error_consumes_down"], notice_without_delivery,
                     "Down of a failed start_monitor delivered", tlc)

    def second_notice(events):
        notice = at(events, "PNotice")
        events.insert(notice + 1, dict(events[notice]))
    require_rejected(by_name["start_link_ready_then_stop"], second_notice,
                     "one notice delivered twice", tlc)

    def managed_as_unmanaged(events):
        events[at(events, "SCommit", "G")]["x"] = "U"
    require_rejected(by_name["start_inherited_thread_group_capacity"], managed_as_unmanaged,
                     "linked child not in its parent's group", tlc)

    def exit_after_error(events):
        answer = events[at(events, "SAnswer", "failed")]
        events.append({"a": "PNotice", "c": answer["c"], "x": "link", "y": "",
                       "z": "Panic", "f": False})
    require_rejected(by_name["start_link_panic_in_started_trapping_parent"], exit_after_error,
                     "Exit to a trapping parent after the start's error", tlc)

    def answer_before_publication(events):
        move(events, at(events, "SAnswer", "failed"), at(events, "SPublish"))
    require_rejected(by_name["start_monitor_error_consumes_down"], answer_before_publication,
                     "error answered before publication without a deadline", tlc)

    def timer_after_ready(events):
        resolved = at(events, "SResolve", "ready")
        c = events[resolved]["c"]
        events.insert(resolved + 1, {"a": "STimer", "c": c, "x": "won", "y": "", "z": "",
                                     "f": False})
    require_rejected(by_name["start_link_ready_then_stop"], timer_after_ready,
                     "init timer wins after a ready commitment", tlc)

    def requested_reason_reported(events):
        events[at(events, "SAnswer", "failed")]["z"] = "Normal"
    require_rejected(by_name["start_kill_and_admin_stop_during_started"],
                     requested_reason_reported,
                     "answer reports a reason other than the final Killed", tlc)

    def admin_stop_fails_start(events):
        # Revision 3's row 3: a stop during started() failed the start.
        stop = at(events, "SAdminStop")
        answer = events[at(events, "SAnswer", "ok", after=stop)]
        answer["x"], answer["z"] = "failed", "Shutdown"
    require_rejected(by_name["start_kill_and_admin_stop_during_started"],
                     admin_stop_fails_start,
                     "an administrative stop during started() fails the start", tlc)

    def resolve_ignores_return(events):
        # Review #291 item 2a: started() returned ready, yet the start
        # resolved as an error (the decision must follow the return).
        events[at(events, "SResolve", "error")]["x"] = "ready"
    require_rejected(by_name["start_monitor_error_consumes_down"],
                     resolve_ignores_return,
                     "a ready return resolved as an error", tlc)

    def deliver_as_drop(events):
        # Review #291 item 2b/2c: the Normal notice owed to P is dropped.
        events[at(events, "SPublish", "deliver")]["x"] = "drop"
        del events[at(events, "PNotice")]
    require_rejected(by_name["start_link_ready_then_stop"], deliver_as_drop,
                     "a delivered notice recorded as dropped (and never delivered)", tlc)

    def notice_never_delivered(events):
        # Item 2c: the log ends with the notice disposed but not delivered.
        del events[at(events, "PNotice")]
    require_rejected(by_name["start_link_ready_then_stop"], notice_never_delivered,
                     "a disposed notice never delivered to the live P", tlc)

    def dispatch_failure_answered_ready(events):
        # Review #291 item 1: the committed child the dispatch lost must
        # resolve killed; a waiter answered `ok` with no ready child is wrong.
        events[at(events, "SAnswer", "failed")]["x"] = "ok"
    require_rejected(by_name["start_dispatch_failure_after_commit_kills_child"],
                     dispatch_failure_answered_ready,
                     "a lost dispatch answers the start ok", tlc)

    def dispatch_failure_unkilled(events):
        del events[at(events, "SKill")]
    require_rejected(by_name["start_dispatch_failure_after_commit_kills_child"],
                     dispatch_failure_unkilled,
                     "a lost dispatch resolves killed without a kill", tlc)

    def abandon_drops_diverted(events):
        events[at(events, "SAbandon")]["f"] = False
    require_rejected(by_name["start_abandon_after_publication_hands_on_exit"],
                     abandon_drops_diverted, "abandoned wait drops the diverted Exit", tlc)

    def continuation_after_message(events):
        move(events, at(events, "SContinue"), at(events, "SHandle") + 1)
    require_rejected(by_name["start_continuation_precedes_queued_messages"],
                     continuation_after_message, "a message handled before the continuation", tlc)

    def stopped_after_failed_init(events):
        # v0.8: a ctx.stop in started() was a ready start that then exited.
        resolved = events[at(events, "SResolve", "stopS")]
        resolved["x"], resolved["y"], resolved["z"] = "ready", "ready", ""
    require_rejected(by_name["start_link_stop_in_started_ends_nontrapping_parent"],
                     stopped_after_failed_init, "Init::stop answered as a ready start", tlc)

    def pending_without_deadline(events):
        events.pop(at(events, "SDeadline"))
    require_rejected(by_name["start_stuck_ignore_answers_pending"], pending_without_deadline,
                     "pending answer before the cleanup deadline", tlc)

    # S8 (design 4.1): the scope's polite stop, and the scope deadline.
    def polite_stop_before_publication(events):
        # The child's Shutdown can only come from the scope's polite stop at
        # the parent's publication (a ready child never exits Shutdown on
        # its own in the model): delivered before it, it is rejected.
        move(events, at(events, "SExit", "Shutdown"), at(events, "PDie"))
    require_rejected(by_name["start_owned_child_shutdown_on_normal_parent_exit"],
                     polite_stop_before_publication,
                     "owned child's Shutdown before the parent's publication", tlc)

    def deadline_before_exit(events):
        move(events, at(events, "PScopeDeadline"), at(events, "PExitBegin"))
    require_rejected(by_name["start_scope_deadline_kills_an_exiting_owned_child"],
                     deadline_before_exit,
                     "scope deadline before the parent's exit began", tlc)

    def deadline_spares_exiting(events):
        # NoScopeKill: an owned member already exiting is not killed.
        events[at(events, "SDie", "Killed")]["x"] = "Shutdown"
    require_rejected(by_name["start_scope_deadline_kills_an_exiting_owned_child"],
                     deadline_spares_exiting,
                     "scope deadline spared an exiting owned member", tlc)

INTROSPECTION_CONTROLS = [
    ("MCIntrospection", "CheckThenAct", "NoChargeFinishedTurn"),
    ("MCIntrospection", "FailedCasKills", "NoChargeFinishedTurn"),
    ("MCIntrospection", "LooseCas", "CommitOnOpen"),
    ("MCIntrospection", "KillBitIgnored", "NoDispatchAfterStop"),
    ("MCIntrospection", "LostBitRunsStopped", "KillSkipsStopped"),
    ("MCIntrospection", "PanicOverKill", "KillDominates"),
    ("MCIntrospection", "StartPanicOverKill", "KillDominates"),
    ("MCIntrospection", "HookPanicOverKill", "KillDominates"),
    ("MCIntrospection", "DropLosesKill", "KillDominates"),
    ("MCIntrospection", "NoInvalidateAtD", "NoCommitAfterD"),
    ("MCIntrospection", "KillRunsStopped", "KillSkipsStopped"),
    ("MCIntrospection", "DispatchAfterStop", "NoDispatchAfterStop"),
    ("MCIntrospection", "StatusInTurn", "StatusBetweenTurns"),
    ("MCIntrospection", "StatusLost", "StatusDischarged"),
    ("MCIntrospection", "StaleStatusReason", "StatusReasonIsFinal"),
    ("MCIntrospection", "DoubleAnswer", "StatusAtMostOnce"),
    ("MCIntrospection", "CallbackAfterGiveUp", "NoCallbackAfterGiveUp"),
    ("MCIntrospection", "RunAfterSkip", "NoCallbackAfterGiveUp"),
    ("MCIntrospection", "CallbackPanicStops", "CallbackPanicContained"),
    ("MCIntrospection", "AnswerPanicStops", "CallbackPanicContained"),
]


def introspection_trace_controls(traces, tlc):
    """Recorded status-turn traces (TraceIntrospection.tla), edited into the
    bugs the design lists: each edit must be rejected."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "introspection-v1"}

    def at(events, action, x=None):
        return next(i for i, e in enumerate(events)
                    if e["a"] == action and (x is None or e["x"] == x))

    def answer_after_skip(events):
        # The callback runs although its admission found the slot closed.
        events.insert(at(events, "Admit", "skip") + 1, {"a": "Answer", "x": "ok"})
    require_rejected(by_name["introspection_status_skipped_after_timeout"], answer_after_skip,
                     "status answered after its admission skipped it", tlc)

    def answer_outside_turn(events):
        # The status answered before its turn (inside another one).
        answer = events.pop(at(events, "Answer"))
        events.insert(at(events, "Dispatch", "status"), answer)
    require_rejected(by_name["introspection_status_between_turns"], answer_outside_turn,
                     "status answered outside its own turn", tlc)

    def panic_ends_actor(events):
        # A caught callback panic treated as a handler panic.
        events[at(events, "End", "status")] = {"a": "Panic", "x": "turn"}
    require_rejected(by_name["introspection_callback_panic_contained"], panic_ends_actor,
                     "a caught callback panic ends the actor", tlc)

    def answered_twice(events):
        # A queued status request answered in a turn after D answered it.
        events.insert(at(events, "Die"), {"a": "Answer", "x": "ok"})
    require_rejected(by_name["introspection_status_queued_at_death_after_kill"], answered_twice,
                     "a status request answered besides its discharge at D", tlc)

    def dispatch_after_kill(events):
        # The kill recorded before the dispatch it must prevent.
        kill = events.pop(at(events, "Kill"))
        events.insert(at(events, "Dispatch"), kill)
    require_rejected(by_name["introspection_status_queued_at_death_after_kill"],
                     dispatch_after_kill, "dispatch after a kill", tlc)

    def stopped_after_kill(events):
        # stopped() decided after a kill.
        events[at(events, "Exit", "skip")]["x"] = "run"
    require_rejected(by_name["introspection_status_queued_at_death_after_kill"],
                     stopped_after_kill, "stopped() run after a kill", tlc)

    def wrong_reason(events):
        # A kill during stopped() lost to Normal.
        events[at(events, "Die")]["x"] = "Shutdown"
    require_rejected(by_name["introspection_kill_during_stopped"], wrong_reason,
                     "a kill during stopped() not the final reason", tlc)

    # The watchdog's fenced kill (design step 4).
    wedged = by_name["introspection_fenced_kill_of_a_wedged_turn"]

    def cas_on_a_closed_word(events):
        # The CAS reported committed after the turn it observed ended.
        cas = events.pop(at(events, "Cas", "ok"))
        events.insert(at(events, "End", "msg") + 1, cas)
    require_rejected(wedged, cas_on_a_closed_word, "a fenced kill committed on a closed word", tlc)

    def failed_cas_kills(events):
        # A failed CAS still records the kill.
        events[at(events, "Cas", "ok")]["x"] = "fail"
    require_rejected(wedged, failed_cas_kills, "a failed CAS that still kills", tlc)

    def commit_after_death(events):
        # The commit and its record after D.
        cas = events.pop(at(events, "Cas", "ok"))
        record = events.pop(at(events, "Record"))
        die = at(events, "Die")
        events[die + 1:die + 1] = [cas, record]
    require_rejected(wedged, commit_after_death, "a fenced kill committed after D", tlc)

    def lost_bit_runs_stopped(events):
        # The record is lost and the end ignores the bit: stopped() runs.
        events.pop(at(events, "Record"))
        exit_at = at(events, "Exit", "skip")
        events[exit_at]["x"] = "run"
        events[exit_at + 1:exit_at + 1] = [{"a": "HookBegin", "x": ""},
                                           {"a": "HookEnd", "x": ""}]
    require_rejected(wedged, lost_bit_runs_stopped,
                     "stopped() begun after a commit whose bit no end consumed", tlc)

    def record_after_next_dispatch(events):
        # The record moved after a later dispatch (nothing may dispatch).
        record = events.pop(at(events, "Record"))
        end = at(events, "End", "msg")
        events[end + 1:end + 1] = [{"a": "Send", "x": "queued"},
                                   {"a": "Dispatch", "x": "msg"}, record]
    require_rejected(wedged, record_after_next_dispatch,
                     "a dispatch after the end of a committed activity", tlc)

    for name, label in [("introspection_fenced_kill_then_handler_panic", "handler"),
                        ("introspection_fenced_kill_then_panic_in_started", "started()"),
                        ("introspection_fenced_kill_then_panic_in_stopped", "stopped()")]:
        def panic_over_kill(events):
            # A panic after the commit wins over the kill.
            events[at(events, "Die")]["x"] = "Panic"
        require_rejected(by_name[name], panic_over_kill,
                         f"a panic in {label} after a commit over Killed", tlc)

    def cas_without_observation(events):
        # The CAS acts on no read of the word (its observation is lost).
        events[:] = [e for e in events if e["a"] != "Observe"]
    require_rejected(wedged, cas_without_observation,
                     "a fenced-kill CAS without the watchdog's observation", tlc)

    def observe_again(events):
        events.insert(at(events, "Observe") + 1, {"a": "Observe", "x": ""})

    def second_watchdog(events):
        # Another watchdog samples the actor right after the first one's
        # observation, where the same watchdog observing again replays
        # (checked below): only the "other" mark rejects it.
        events.insert(at(events, "Observe") + 1, {"a": "Observe", "x": "other"})
    require_accepted(wedged, observe_again,
                     "the same watchdog observing again", tlc)
    require_rejected(wedged, second_watchdog,
                     "a second watchdog's observation in a one-watchdog trace", tlc)

    lost = by_name["introspection_fenced_kill_loses_to_the_end_swap"]

    def stale_cas_commits(events):
        # The observed turn ended, yet the stale CAS commits and records.
        cas = at(events, "Cas", "fail")
        events[cas]["x"] = "ok"
        events.insert(cas + 1, {"a": "Record", "x": ""})
    require_rejected(lost, stale_cas_commits,
                     "a stale fenced-kill CAS committing after the end swap", tlc)

    def drop_loses_kill(events):
        # A kill committed before the runtime drop: the reason not Killed.
        events[at(events, "Die")]["x"] = "Shutdown"
    require_rejected(by_name["introspection_fenced_kill_then_runtime_drop"], drop_loses_kill,
                     "a committed kill lost by the runtime drop", tlc)

    def started_kill_runs_stopped(events):
        # A kill during started(): stopped() run anyway.
        exit_at = at(events, "Exit", "skip")
        events[exit_at]["x"] = "run"
        events[exit_at + 1:exit_at + 1] = [{"a": "HookBegin", "x": ""},
                                           {"a": "HookEnd", "x": ""}]
    require_rejected(by_name["introspection_fenced_kill_during_started"],
                     started_kill_runs_stopped, "stopped() run after a kill in started()", tlc)


def disposal_trace_controls(traces, tlc, directory):
    """Disposal traces Disposal.tla must reject: edits of recorded traces,
    and traces recorded from deliberately broken code (`controls/`)."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "disposal-v1"}

    def wake_before_expire(events):
        expire = next(i for i, e in enumerate(events) if e["a"] == "Expire" and e["x"] == "wake")
        run = next(i for i, e in enumerate(events)
                   if e["a"] == "Run" and e["id"] == events[expire]["id"])
        events.insert(expire, events.pop(run))
    require_rejected(by_name["disposal_expired_callers"], wake_before_expire,
                     "a wake-up run before its slot's transition", tlc)

    def run_before_submit(events):
        run = next(i for i, e in enumerate(events) if e["a"] == "Run")
        submit = next(i for i, e in enumerate(events) if e["a"] == "Submit")
        events.insert(submit, events.pop(run))
    require_rejected(by_name["disposal_released_payloads"], run_before_submit,
                     "a payload run by a worker before the hand-off", tlc)

    def drop_while_held(events):
        next(e for e in events if e["a"] == "Settle" and e["x"] == "held")["x"] = "dropped"
    require_rejected(by_name["disposal_held_until_death"], drop_while_held,
                     "a handed-off payload dropped while the owner's hold is on", tlc)

    def missing_start(events):
        next(e for e in events if e["a"] in {"Submit", "Take"} and e["x"] == "spawn")["x"] = ""
    spawning = next(t for t in by_name.values()
                    if any(e["a"] in {"Submit", "Take"} and e["x"] == "spawn" for e in t["events"]))
    require_rejected(spawning, missing_start,
                     "a worker start the start rule requires is not decided", tlc)

    def serial_in_one_entry(events):
        # Two items of one visit run by one worker after one Take.
        takes = [i for i, e in enumerate(events) if e["a"] == "Take"]
        events.pop(takes[1])
    require_rejected(by_name["disposal_expired_callers"], serial_in_one_entry,
                     "a worker runs an item it never took", tlc)

    # Recorded from code with `disposal.batch_serial` (the shared-batch bug).
    for path in sorted((directory / "controls").glob("disposal_*.json")):
        control = json.loads(path.read_text())
        require_rejected(control, lambda events: None,
                         f"recorded from broken code: {control['name']}", tlc)


def reply_trace_controls(traces, tlc):
    """Edits of recorded reply-slot traces that DeferredReplies.tla must
    reject."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "replies-v1"}

    def overload_below_bound(events):
        next(e for e in events if e["a"] == "Discharge")["x"] = "overloaded"
    require_rejected(by_name["replies_in_turn"], overload_below_bound,
                     "Overloaded with a free credit", tlc)

    def reply_after_death(events):
        held = next(e for e in events if e["a"] == "Send")
        events.append({"a": "Discharge", "r": held["r"], "x": "ok"})
    require_rejected(by_name["replies_death"], reply_after_death,
                     "stored token answered after death", tlc)

    def discharge_twice(events):
        first = next(i for i, e in enumerate(events) if e["a"] == "Discharge")
        events.insert(first + 1, dict(events[first], x="ok"))
    require_rejected(by_name["replies_expired"], discharge_twice,
                     "second discharge of an expired request", tlc)

    def dropped_before_dispatch(events):
        dispatch = next(i for i, e in enumerate(events) if e["a"] == "Dispatch")
        drop = next(i for i, e in enumerate(events) if e.get("x") == "dropped")
        events.insert(dispatch, events.pop(drop))
    require_rejected(by_name["replies_unused"], dropped_before_dispatch,
                     "unused obligation dropped before its turn", tlc)

    def stopped_before_death(events):
        # Rank 11 before 5e: the token unwound by the panicking turn was
        # answered Stopped at once, before the death point fixed the reason.
        held = next(e for e in events if e["a"] == "Send")
        exit_at = next(i for i, e in enumerate(events) if e["a"] == "Exit")
        events.insert(exit_at, {"a": "Discharge", "r": held["r"], "x": "stopped"})
    require_rejected(by_name["replies_panic"], stopped_before_death,
                     "exit error answered Stopped before the death point", tlc)

    def at(events, action, x=None, start=0):
        return next(i for i, e in enumerate(events)
                    if i >= start and e["a"] == action and (x is None or e["x"] == x))

    def move(events, src, dst):
        events.insert(dst, events.pop(src))

    def shorten_closed(events):
        # Shorten a slot that was already answered.
        i = at(events, "Shorten")
        r = events[i]["r"]
        answered = next(j for j, e in enumerate(events)
                        if e["a"] == "Discharge" and e["r"] == r)
        move(events, i, answered)
    require_rejected(by_name["replies_shorten"], shorten_closed,
                     "deadline shortened after the reply", tlc)

    def second_job_shares(events):
        # A second job for a request whose first job still runs, with no
        # free credit (BOUND = 1): ShareRunning.
        events[at(events, "PipeReply", "refused")]["x"] = "linked"
    require_rejected(by_name["replies_job_deadline"], second_job_shares,
                     "second linked job without a credit", tlc)

    def notified_twice(events):
        i = at(events, "JobNotify")
        events.insert(i + 1, dict(events[i]))
    require_rejected(by_name["replies_job_done"], notified_twice,
                     "job notification taken twice", tlc)

    def end_before_notify(events):
        # The job's work ends while its deadline notification is pending.
        move(events, at(events, "JobEnd"), at(events, "JobNotify"))
    require_rejected(by_name["replies_job_deadline"], end_before_notify,
                     "job ended before its notification was taken", tlc)

    def cancel_while_waiting(events):
        # Cancelled while its caller still waits (no give-up, no exit).
        move(events, at(events, "JobCancel"), at(events, "Discharge", "abandoned"))
    require_rejected(by_name["replies_job_cancelled"], cancel_while_waiting,
                     "linked job cancelled while its caller waits", tlc)

    def call_before_job(events):
        move(events, at(events, "CallB"), at(events, "PipeReply"))
    require_rejected(by_name["replies_downstream_now"], call_before_job,
                     "downstream request with no running job", tlc)

    def dispatch_without_call(events):
        events.pop(at(events, "CallB"))
    require_rejected(by_name["replies_downstream_now"], dispatch_without_call,
                     "B dispatches a request no job made", tlc)

    def reply_before_defer(events):
        move(events, at(events, "BReply"), at(events, "BDispatch"))
    require_rejected(by_name["replies_downstream_later"], reply_before_defer,
                     "B answers a request it has not deferred", tlc)

    def stuck_while_running(events):
        # The cleanup deadline before exit began.
        move(events, at(events, "Stuck"), at(events, "Exit"))
    require_rejected(by_name["replies_stuck"], stuck_while_running,
                     "cleanup deadline before exit", tlc)


def lifecycle_trace_controls(traces, tlc):
    """Edits of recorded base-lifecycle traces that Lifecycle.tla must
    reject: each reintroduces a v0.7 behaviour or breaks a rank 5e/5g rule."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "lifecycle-v1"}

    def spawned(events, n):
        return [e["t"] for e in events if e["a"] == "Spawn"][n - 1]

    def index(events, action, x=None, after=0):
        return next(i for i, e in enumerate(events)
                    if i >= after and e["a"] == action and (x is None or e["x"] == x))

    def hook_after_kill(events):
        events[index(events, "Hook", "skip")]["x"] = "run"
    require_rejected(by_name["lifecycle_kill_queued_request"], hook_after_kill,
                     "stopped() runs after a kill", tlc)

    def killed_as_kill(events):
        events[index(events, "Die", "Killed")]["x"] = "Kill"
    require_rejected(by_name["lifecycle_kill_queued_request"], killed_as_kill,
                     "a kill ends Kill instead of Killed (v0.7)", tlc)

    def publish_before_death(events):
        events.insert(index(events, "Die"), events.pop(index(events, "Publish")))
    require_rejected(by_name["lifecycle_kill_queued_request"], publish_before_death,
                     "publication before the death point", tlc)

    def untrapped_runs_hook(events):
        events[index(events, "Hook", "skip")]["x"] = "run"
    require_rejected(by_name["lifecycle_untrapped_signal"], untrapped_runs_hook,
                     "stopped() runs after an untrapped exit signal (v0.7)", tlc)

    def normal_signal_stops(events):
        # v0.7: a Normal signal stopped a non-trapping actor.
        at = index(events, "Signal", "Normal")
        events[at + 1:at + 1] = [
            {"a": "Hook", "t": events[at]["t"], "s": 0, "x": "skip", "m": 0, "k": "", "o": ""}]
    require_rejected(by_name["lifecycle_untrapped_signal"], normal_signal_stops,
                     "a Normal exit signal stops a non-trapping actor (v0.7)", tlc)

    def down_with_real_reason(events):
        down = next(e for e in events if e["a"] == "Deliver" and e["k"] == "down")
        down["x"] = "Normal"
    require_rejected(by_name["lifecycle_late_registrations"], down_with_real_reason,
                     "late monitor's Down carries the real reason, not NoProc (v0.7)", tlc)

    def late_link_with_real_reason(events):
        notice = next(e for e in events if e["a"] == "Deliver" and e["k"] == "link")
        notice["x"] = "Normal"
    require_rejected(by_name["lifecycle_late_registrations"], late_link_with_real_reason,
                     "late link's notice carries the real reason, not NoProc (v0.7)", tlc)

    def notice_after_unlink(events):
        a1, a2 = spawned(events, 1), spawned(events, 2)
        at = next(i for i, e in enumerate(events) if e["a"] == "Publish" and e["t"] == a2)
        events.insert(at + 1, {"a": "Deliver", "t": a1, "s": a2, "x": "Shutdown",
                               "m": 0, "k": "link", "o": "death"})
    require_rejected(by_name["lifecycle_unlink_fence"], notice_after_unlink,
                     "death notice delivered after unlink (v0.7 fence)", tlc)

    def down_after_demonitor(events):
        a1, a2 = spawned(events, 1), spawned(events, 2)
        m = next(e["m"] for e in events if e["a"] == "Monitor")
        at = next(i for i, e in enumerate(events) if e["a"] == "Publish" and e["t"] == a2)
        events.insert(at + 1, {"a": "Deliver", "t": a1, "s": a2, "x": "Normal",
                               "m": m, "k": "down", "o": "death"})
    require_rejected(by_name["lifecycle_demonitor_fence"], down_after_demonitor,
                     "Down delivered after demonitor (v0.7 fence)", tlc)

    def parent_exit_as_exit(events):
        a2 = spawned(events, 2)
        next(e for e in events if e["a"] == "Dispatch" and e["t"] == a2
             and e["k"] == "pexit")["k"] = "exit"
    require_rejected(by_name["lifecycle_parent_exit"], parent_exit_as_exit,
                     "parent Shutdown reaches exit_received", tlc)

    def drop_keeps_normal(events):
        events[index(events, "Drop")]["x"] = "Normal"
    require_rejected(by_name["lifecycle_runtime_drop"], drop_keeps_normal,
                     "runtime drop ends Normal instead of Killed (v0.7)", tlc)

    # Actor-to-actor messages (the model's Send).
    def send_after_death(events):
        send = index(events, "Send")
        die = index(events, "Die", "Shutdown")
        events.insert(die, events.pop(send))
    require_rejected(by_name["lifecycle_message_then_exit"], send_after_death,
                     "message sent by an actor after its death point", tlc)

    def notice_before_message(events):
        send = events.pop(index(events, "Send"))
        deliver = index(events, "Deliver")
        events.insert(deliver + 1, send)
    require_rejected(by_name["lifecycle_message_then_exit"], notice_before_message,
                     "death notice overtakes the dying actor's earlier message", tlc)

    def message_as_request(events):
        msg = index(events, "Dispatch")
        while events[msg]["k"] != "msg":
            msg = index(events, "Dispatch", after=msg + 1)
        events[msg]["k"] = "req"
    require_rejected(by_name["lifecycle_threads_actor_message"], message_as_request,
                     "actor-to-actor message dispatched as an outside request", tlc)


def coordinator_trace_controls(traces, tlc):
    """Edits of recorded ActorSystem shutdown traces that Coordinator.tla
    must reject: each erases or reorders what begin_shutdown enforces."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "coordinator-v1"}

    def at(events, action, start=0):
        return next(i for i, e in enumerate(events) if i >= start and e["a"] == action)

    def signal_before_join(events):
        # The next root signalled while the previous one is still stopping.
        second = at(events, "StopNext", at(events, "StopNext") + 1)
        events.insert(at(events, "Finish"), events.pop(second))
    require_rejected(by_name["coordinator_ordered"], signal_before_join,
                     "root signalled before the previous one joined", tlc)

    def admission_order(events):
        # Stop the first-admitted root first (forward instead of reverse order).
        stop = at(events, "StopNext")
        events[stop]["c"] = events[0]["n"]
        events[stop + 1]["c"] = events[0]["n"]
    require_rejected(by_name["coordinator_ordered"], admission_order,
                     "roots stopped in admission order", tlc)

    def release_before_join(events):
        events.insert(at(events, "Emergency") + 1, events.pop(at(events, "Join")))
    require_rejected(by_name["coordinator_crash"], release_before_join,
                     "runtime released before every root joined", tlc)

    def no_kill_at_grace(events):
        events[at(events, "Emergency")]["x"] = "shutdown"
    require_rejected(by_name["coordinator_grace"], no_kill_at_grace,
                     "remaining roots not killed when the grace expired", tlc)

    def kill_without_expiry(events):
        events.pop(at(events, "GraceExpired"))
    require_rejected(by_name["coordinator_grace"], kill_without_expiry,
                     "kill pass before the grace expired", tlc)

    def failure_lost(events):
        events[at(events, "Crash")]["x"] = "lost"
    require_rejected(by_name["coordinator_crash"], failure_lost,
                     "coordinator panic not reported", tlc)

    def kill_after_panic(events):
        events[at(events, "Emergency")]["x"] = "kill"
    require_rejected(by_name["coordinator_crash"], kill_after_panic,
                     "panic fallback kills instead of stopping with Shutdown", tlc)


def job_trace_controls(traces, tlc):
    """Edits of recorded pipe-to-self job traces that DeferredJobs.tla must
    reject: each erases or reorders what the job core enforces."""
    by_name = {t["name"]: t for t in traces if t.get("schema") == "jobs-v1"}

    def deliver_replaced(events):
        next(e for e in events if e["a"] == "Dispatch" and e["fenced"])["fenced"] = False
    require_rejected(by_name["jobs_keyed_fenced"], deliver_replaced,
                     "replaced keyed job's terminal message delivered", tlc)

    def emit_after_terminal(events):
        finish = next(i for i, e in enumerate(events) if e["a"] == "Finish")
        last_emit = max(i for i, e in enumerate(events) if e["a"] == "Emit")
        events.insert(last_emit, events.pop(finish))
    require_rejected(by_name["jobs_emits"], emit_after_terminal,
                     "emit enqueued after the terminal message", tlc)

    def skip_credit_return(events):
        events.remove(next(e for e in events if e["a"] == "Dispatch"))
    require_rejected(by_name["jobs_emits"], skip_credit_return,
                     "second emit with its credit still in flight", tlc)

    def second_terminal(events):
        next(e for e in events if e["a"] == "Finish")["x"] = "notified"
    require_rejected(by_name["jobs_deadline"], second_terminal,
                     "terminal message after the job deadline's", tlc)

    def forget_cancel(events):
        events.remove(next(e for e in events if e["a"] == "Cancel"))
    require_rejected(by_name["jobs_cancelled"], forget_cancel,
                     "quiet finish of a job that was never cancelled", tlc)

    def dispatch_after_exit(events):
        exit_at = next(i for i, e in enumerate(events) if e["a"] == "Exit")
        dispatch = next(e for e in events if e["a"] == "Dispatch")
        events.remove(dispatch)
        events.insert(exit_at, dispatch)
    require_rejected(by_name["jobs_plain"], dispatch_after_exit,
                     "dispatch after the owner's exit", tlc)

    # Delayed emits (emit_at) and held results.
    def release_before_fire(events):
        release = next(i for i, e in enumerate(events) if e["a"] == "Release")
        fire = next(i for i, e in enumerate(events) if e["a"] == "Fire")
        events.insert(fire, events.pop(release))
    require_rejected(by_name["jobs_held_release"], release_before_fire,
                     "held result released before its last delayed emit fired", tlc)

    def terminal_while_scheduled(events):
        next(e for e in events if e["a"] == "Finish")["x"] = "notified"
    require_rejected(by_name["jobs_held_release"], terminal_while_scheduled,
                     "terminal message enqueued while a delayed emit is scheduled", tlc)

    def release_without_last_fire(events):
        next(e for e in events if e["a"] == "Fire")["rel"] = False
    require_rejected(by_name["jobs_held_release"], release_without_last_fire,
                     "held result released by a fire that did not take it", tlc)

    def emit_after_deadline(events):
        next(e for e in events if e["a"] == "Fire")["x"] = "emit"
    require_rejected(by_name["jobs_held_deadline"], emit_after_deadline,
                     "delayed emit enqueued after the job deadline took the result", tlc)

    def fire_unscheduled(events):
        events.remove(next(e for e in events if e["a"] == "Schedule"))
    require_rejected(by_name["jobs_due_now"], fire_unscheduled,
                     "delayed emit fired without being scheduled", tlc)

    def drop_before_cancel(events):
        cancel = next(i for i, e in enumerate(events) if e["a"] == "Cancel")
        fire = next(i for i, e in enumerate(events) if e["a"] == "Fire")
        events.insert(cancel, events.pop(fire))
    require_rejected(by_name["jobs_cancel_scheduled"], drop_before_cancel,
                     "delayed emit dropped while the job still accepts it", tlc)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("traces", type=Path)
    parser.add_argument("--tlc", default=os.environ.get("TLC", "tlc"))
    args = parser.parse_args()
    traces = [json.loads(path.read_text()) for path in args.traces.glob("*.json")]
    context = next(t for t in traces if t["name"] == "context_exit_reasons")
    def erase_abnormal_exit(events):
        for event in events:
            if event.get("x") == "Kill":
                event["x"] = "Normal"
    require_rejected(context, erase_abnormal_exit,
                     "transient restart after erased abnormal context exit", args.tlc)
    drain = next(t for t in traces if t["name"] == "queued_drop_panic")
    def erase_drain_failure(events):
        for event in events:
            if event.get("x") == "Panic":
                event["x"] = "Normal"
    require_rejected(drain, erase_drain_failure,
                     "transient restart after erased queued destructor panic", args.tlc)
    shutdown = next(t for t in traces if t["name"] == "queued_drop_shutdown_restarts")
    def drop_cleanup_failure(events):
        # v0.8: a cleanup failure after Shutdown projects to the abnormal
        # class; projecting the raw Shutdown instead must reject the restart.
        for event in events:
            if event.get("a") == "SelfExit" and event.get("x") == "Panic":
                event["x"] = "Shutdown"
    require_rejected(shutdown, drop_cleanup_failure,
                     "transient restart after a Shutdown without its cleanup failure", args.tlc)
    replacement = next(t for t in traces if t["name"] == "transient_replacement_normal_before_ready")
    def fail_instead_of_retry(events):
        failed = next(i for i, e in enumerate(events)
                      if e["a"] == "StartupFailed" and e["x"] == "Normal")
        decide = next(e for e in events[failed:] if e["a"] == "Decide")
        decide["x"] = "fail"
    require_rejected(replacement, fail_instead_of_retry,
                     "Transient replacement failing the tree instead of retrying", args.tlc)
    cohort = next(t for t in traces if t.get("schema") == "cohort-v1" and t["strategy"] == "OneForAll")
    tree = next(t for t in traces if t.get("schema") == "tree-v1" and any(e["a"] == "TPropagate" for e in t["events"]))
    require_rejected(cohort, move_resume_early, "resume before cohort cleanup", args.tlc)
    require_rejected(cohort, wrong_selection, "wrong strategy selection", args.tlc)
    require_rejected(tree, remove_descendant_done, "parent join before descendant completion", args.tlc)
    require_rejected(tree, false_propagation, "propagation without cancellation", args.tlc)
    unsafe_final_event(cohort, args.tlc)
    for fault in ("Selection", "Cleanup", "Retirement", "Closed"):
        model_fault("MCCohortsAll", fault, args.tlc)
    # Needs a second generation within one round (MaxGen 3).
    model_fault("MCCohortsAllSupersession", "InPlaceRetry", args.tlc)
    model_fault("MCCohortsAll", "FirstStartRetry", args.tlc, invariant="Safety")
    # Rank 5f: v0.7 charged every rebuilt child of a round.
    named_fault("MCCohortsAll", "PerChildCharge", "RoundCharged", args.tlc)
    # V3: a round gave up on a stopped child after one interval, without
    # the kill (the bug fixed with CKill/CStuck).
    named_fault("MCCohortsAll", "StuckWithoutKill", "StuckOnlyAfterKill", args.tlc)
    stuck = next(t for t in traces if t["name"] == "collateral-stuck-OneForAll")
    def stuck_without_kill(events):
        events.remove(next(e for e in events if e["a"] == "CKill"))
    require_rejected(stuck, stuck_without_kill,
                     "a collateral child's slot stuck without its kill", args.tlc)
    killed = next(t for t in traces if t["name"] == "collateral-killed-RestForOne")
    def stuck_before_its_kill(events):
        kill = next(i for i, e in enumerate(events) if e["a"] == "CKill")
        events.insert(kill, dict(events[kill], a="CStuck"))
    require_rejected(killed, stuck_before_its_kill,
                     "a collateral child's slot stuck before its kill", args.tlc)
    # Unified start section 9: OneForOne restarts an ignored child (OTP's
    # undefined pid has no exit to restart it from).
    spec_mutation("MCSupervision", "Supervision.tla", "IgnoreRetried",
                  r'Goto\(c, IF Mode\[c\] = "Temporary" THEN "finish" ELSE "ignored"\)',
                  r'Goto(c, IF Mode[c] = "Temporary" THEN "finish" ELSE "top")',
                  "IgnoredNotRestarted", args.tlc)
    # A OneForAll/RestForOne round leaves an ignored Permanent child stopped
    # instead of starting it again with the cohort.
    named_fault("MCCohortsAll", "IgnoreSkippedInCohort", "RoundCoversRange", args.tlc)
    named_fault("MCCohortsRest", "IgnoreSkippedInCohort", "RoundCoversRange", args.tlc)
    ignored = next(t for t in traces if t.get("name") == "ignored_children")
    def restart_ignored(events):
        at = next(i for i, e in enumerate(events) if e["a"] == "Ignore")
        events.insert(at + 1, dict(events[at], a="LoopTop", x="backoff", n=0))
    require_rejected(ignored, restart_ignored,
                     "OneForOne restarting an ignored child", args.tlc)
    skipped = next(t for t in traces if t.get("name") == "ignore-OneForAll")
    def skip_ignored(events):
        at = next(i for i, e in enumerate(events) if e["a"] == "Ignore")
        child = events[at]["c"]
        next(e for e in events[at:] if e["a"] == "CAssign" and e["c"] == child)["x"] = "false"
    require_rejected(skipped, skip_ignored,
                     "a round leaving an ignored child out of its cohort", args.tlc)
    for label, pattern, replacement in SUPERVISION_S1_CONTROLS:
        spec_mutation("MCSupervision", "Supervision.tla", label, pattern, replacement,
                      "RestartFollowsPolicy", args.tlc)
    # V3 under OneForOne: a stopped child given up on (stuck) after one
    # interval, without the kill (the round-stop bug, here on a stop turn).
    spec_mutation("MCSupervision", "Supervision.tla", "StuckWithoutKill",
                  r'(CleanupStuck\(c\) ==\s*/\\ pc\[c\] \\in \{"cleanup", "killing")\}',
                  r'\1, "stopping"}', "StuckOnlyAfterKill", args.tlc)
    # v0.8's supervisor wait: it gave up on a stopped child at one
    # shutdown_timeout, racing the controller's kill.
    spec_mutation("MCSupervision", "Supervision.tla", "AbandonBeforeKill",
                  r'pc\[sidx\] \\notin \{"stopping", ', r'pc[sidx] \\notin {',
                  "StuckOnlyAfterKill", args.tlc)
    # V3 for a generation stopped before publication: its cleanup stuck
    # after one interval without the kill (planted bug 40), and the
    # supervisor's wait giving up on it before the kill.
    spec_mutation("MCSupervision", "Supervision.tla", "UnpublishedStuckWithoutKill",
                  r'(CleanupStuck\(c\) ==\s*/\\ pc\[c\] \\in \{"cleanup", "killing")\}',
                  r'\1, "abandoned"}', "StuckOnlyAfterKill", args.tlc)
    spec_mutation("MCSupervision", "Supervision.tla", "AbandonUnpublishedBeforeKill",
                  r'pc\[sidx\] \\notin \{"stopping", "abandoned", "constructing"\}',
                  r'pc[sidx] \\notin {"stopping"}', "StuckOnlyAfterKill", args.tlc)
    unpublished = next(t for t in traces if t.get("name") == "unpublished_stuck")
    def unpublished_stuck_without_kill(events):
        events.remove(next(e for e in events if e["a"] == "CleanupKill"))
    require_rejected(unpublished, unpublished_stuck_without_kill,
                     "an unpublished generation stuck without its kill", args.tlc)
    stuck = next(t for t in traces if t.get("name") == "shutdown_deadline_slow_stop")
    def stop_stuck_without_kill(events):
        events.remove(next(e for e in events if e["a"] == "CleanupKill"))
    require_rejected(stuck, stop_stuck_without_kill,
                     "a stopped child's slot stuck without its kill", args.tlc)
    killed = next(t for t in traces if t.get("name") == "shutdown_kill")
    def stop_stuck_before_its_kill(events):
        kill = next(i for i, e in enumerate(events) if e["a"] == "CleanupKill")
        events.insert(kill, dict(events[kill], a="CleanupStuck"))
    require_rejected(killed, stop_stuck_before_its_kill,
                     "a stopped child's slot stuck before its kill", args.tlc)
    deferred = next(t for t in traces if t["name"] == "ready_exit_deferred")
    def decide_at_once(events):
        # v0.7: no deferral; the restart decision is taken during startup,
        # where the deferral was recorded (before SupStartDone).
        at = next(i for i, e in enumerate(events) if e["a"] == "DeferExit")
        child = events[at]["c"]
        undefer = next(i for i, e in enumerate(events) if e["a"] == "Undefer")
        decide = next(i for i, e in enumerate(events)
                      if i > undefer and e["a"] == "Decide" and e["c"] == child)
        events[at] = events.pop(decide)
        events.pop(undefer)
    require_rejected(deferred, decide_at_once,
                     "ready child's exit decided during the initial start", args.tlc)
    model_fault("MCCoordinator", "ReleaseEarly", args.tlc)
    model_fault("MCCoordinator", "ForgetFailure", args.tlc)
    model_fault("MCCoordinator", "ForgetSignal", args.tlc, invariant="JoinAfterAllSignalled")
    # A root left unsignalled is also left unkilled at grace expiry: drop
    # GraceKillsRemaining too, so the run reaches the liveness check.
    model_fault("MCCoordinator", "ForgetSignal", args.tlc, temporal=True,
                drop=("JoinAfterAllSignalled", "GraceKillsRemaining"))
    model_fault("MCCoordinator", "RollbackReady", args.tlc, invariant="OrderedShutdown")
    # v0.8 grace expiry: no kill (a stuck trapping root holds the join), or a
    # kill in the ordered loop (stopped() skipped before the grace expired).
    model_fault("MCCoordinator", "NoKillAtGrace", args.tlc, invariant="GraceKillsRemaining")
    model_fault("MCCoordinator", "KillEarly", args.tlc, invariant="KillOnlyAtGrace")
    model_fault("MCNested", "Join", args.tlc)
    # A Temporary child restarted after a panic (MCSupervision has no
    # Temporary child, so only MCSupervisionTemporary can catch this).
    source_fault("MCSupervisionTemporary", "Supervision.tla",
                 '\\/ m = "Permanent"\n', '\\/ m \\in {"Permanent", "Temporary"}\n',
                 "TemporaryStartsOnce", args.tlc)
    model_fault("MCNested", "Propagation", args.tlc, temporal=True)
    for module, fault, invariant in DEFERRED_CONTROLS:
        named_fault(module, fault, invariant, args.tlc)
    job_trace_controls(traces, args.tlc)
    coordinator_trace_controls(traces, args.tlc)
    reply_trace_controls(traces, args.tlc)
    disposal_trace_controls(traces, args.tlc, args.traces)
    lifecycle_trace_controls(traces, args.tlc)
    start_trace_controls(traces, args.tlc)
    introspection_trace_controls(traces, args.tlc)
    for module, fault, invariant in LIFECYCLE_CONTROLS:
        named_fault(module, fault, invariant, args.tlc)
    for module, fault, invariant in INTROSPECTION_CONTROLS:
        named_fault(module, fault, invariant, args.tlc)
    for fault, prop in LIFECYCLE_TEMPORAL_CONTROLS:
        named_temporal("MCLifecycleLive", fault, prop, args.tlc, LIFECYCLE_SMALL)
    start_controls(args.tlc)


if __name__ == "__main__":
    main()
