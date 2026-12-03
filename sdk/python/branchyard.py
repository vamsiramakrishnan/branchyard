"""Delegate work to child branches from Python, by running `by ... --json`.

Inside a harness that Branchyard runs with delegation, every call acts as
that harness's branch and only on its descendants: `by` finds the branch
from the BRANCHYARD_DELEGATION token the engine set, and the engine checks
it. Outside a harness, `by` acts with your authority on the repository.

Standard library only, with `branchyard_client` beside it (installed
with it, and by Branchyard for a delegating turn). `by` is BRANCHYARD_BY
when set, else `by` on PATH. Every failure raises a BranchyardError
subclass carrying the error's kind, as `by --json` reported it; the classes
are `branchyard_client`'s, the same ones its HTTP client raises:

    import branchyard

    child = branchyard.spawn("Make the parser test deterministic",
                             harness="codex", budget_usd=0.5)
    done = branchyard.wait(child.name)
    if done.status.state == "ready":       # or done.status["state"]
        branchyard.integrate(child.name)

A harness may also end its turn while its children run: Branchyard starts
its next turn once they have all settled, with a summary of what each did.

`branchyard_client.connect()` is these calls as one API that runs the same
script outside a harness too, over HTTP (docs/sdk.md).

Not guaranteed: anything `by` does not. This module adds no authority,
retries nothing, and waits only when asked.
"""

import dataclasses
import json
import os
import subprocess
import threading
from typing import Any, Optional, Union

__all__ = [
    "Advice",
    "AiplexClient",
    "ApprovalAsk",
    "ArtifactRef",
    "Asked",
    "BranchyardError",
    "Brief",
    "Cancelled",
    "CheckFailedError",
    "CheckNotStartedError",
    "CheckReport",
    "CheckTimedOutError",
    "Children",
    "ConflictError",
    "Delegated",
    "DeniedError",
    "EventPage",
    "Graph",
    "GraphApplied",
    "Inbox",
    "Inspection",
    "InvalidRequestError",
    "Merged",
    "MergedAll",
    "Message",
    "ModelCall",
    "NotFoundError",
    "NotRunningError",
    "Obligation",
    "QuotaExceededError",
    "Reported",
    "RunningError",
    "ScratchArea",
    "ScratchLock",
    "Sent",
    "SkillsTrustPolicy",
    "Spawned",
    "StaleRevisionError",
    "Status",
    "StatusReport",
    "Steer",
    "SteerRefusedError",
    "UnsupportedError",
    "Waited",
    "advise",
    "answer",
    "answer_approval",
    "apply_graph",
    "approve_plan",
    "ask",
    "brief",
    "cancel",
    "canonical_skill_bundle_digest",
    "check",
    "children",
    "create_scratch",
    "delegate",
    "discard",
    "escalate",
    "events",
    "get_artifact",
    "graph",
    "handoff",
    "inbox",
    "inspect",
    "integrate",
    "list_artifacts",
    "list_scratch",
    "lock_scratch",
    "message",
    "obligations",
    "publish",
    "reject_plan",
    "report",
    "report_status",
    "send",
    "share_artifact",
    "share_scratch",
    "skills_fork",
    "skills_list",
    "skills_publish",
    "skills_pull",
    "skills_share",
    "spawn",
    "steer",
    "unlock_scratch",
    "wait",
    "wait_all",
    "wait_any",
]


# The error classes are `branchyard_client`'s, so code that catches them
# runs the same inside a harness and over HTTP; each carries `kind` and
# `code` (the same value), `message` and `detail`. Branchyard installs both
# modules for a delegating turn.
from branchyard_client import (
    AiplexClient,
    BranchyardError,
    CheckFailedError,
    CheckNotStartedError,
    CheckTimedOutError,
    ConflictError,
    DeniedError,
    InvalidRequestError,
    ModelCall,
    NotFoundError,
    NotRunningError,
    QuotaExceededError,
    RunningError,
    SkillsTrustPolicy,
    StaleRevisionError,
    SteerRefusedError,
    UnsupportedError,
    _extract_aiplex_error_code,
    _extract_aiplex_request_id,
    _extract_model_call,
    _extract_retry_after,
    _nonempty_str,
    canonical_skill_bundle_digest,
    error_for_code,
)


class Status(dict):
    """A branch's status as `by --json` gives it, such as
    {"state": "budget_exceeded", "limit": "max_usd"}: still a dict, so
    `status["state"]` works, whose keys also read as attributes:
    `status.state`, `status.reason`, `status.limit`, `status.target`,
    `status.commit` (None when the state has no such field). It compares
    equal to its state's name: `status == "ready"`.
    """

    _FIELDS = ("state", "reason", "limit", "target", "commit")

    @property
    def aiplex_error_code(self) -> Optional[str]:
        """The AIPlex refusal code recorded on the status, else None."""
        return _extract_aiplex_error_code(None, self)

    @property
    def aiplex_request_id(self) -> Optional[str]:
        """The AIPlex request id recorded on the status, else None."""
        return _extract_aiplex_request_id(self)

    @property
    def retry_after(self) -> Optional[float]:
        """The `Retry-After` delay in seconds recorded on the status, else None."""
        return _extract_retry_after(self)

    def __getattr__(self, name: str) -> Any:
        try:
            return self[name]
        except KeyError:
            if name in Status._FIELDS:
                return None
            raise AttributeError(name) from None

    def __eq__(self, other: object) -> bool:
        if isinstance(other, str):
            return self.get("state") == other
        return dict.__eq__(self, other)

    def __ne__(self, other: object) -> bool:
        return not self.__eq__(other)

    __hash__ = None  # type: ignore[assignment]

    def __str__(self) -> str:
        return str(self.get("state", ""))


@dataclasses.dataclass
class Spawned:
    name: str
    git_branch: str
    harness: str
    profile: str
    base: str
    depth: int
    status: Status
    budget: dict[str, Any]
    # The rig seat the child fills; None when it was spawned without one.
    seat: Optional[str] = None
    # The siblings it waits for; it is {"state": "waiting"} until they settle.
    depends_on: Optional[list[str]] = None
    # The check its merge must pass when it is integrated, and whether it
    # is its parent's: siblings sharing a whole-suite check are integrated
    # together, integrate(a, b).
    check: Optional[list[str]] = None
    check_inherited: Optional[bool] = None
    # The model its harness runs; None for the harness's default.
    model: Optional[str] = None
    # The paths it owns, as normalized; None when it was given none.
    owns: Optional[list[str]] = None
    # It was left to the engine to land; None when it was not.
    land: Optional[bool] = None
    # Its reviewer before it lands: {"harness", "model", "rubric",
    # "budget_usd"}; None when it has none.
    review: Optional[dict[str, Any]] = None
    # What it waits for when no prerequisite holds it: a free slot on its
    # harness ([usage] max_running).
    waiting_for: Optional[str] = None


@dataclasses.dataclass
class Inspection:
    name: str
    status: Status
    harness: str
    profile: str
    parent: Optional[str]
    children: list[str]
    depth: int
    turns: int
    candidate: Optional[dict[str, Any]]
    cost_usd: Optional[float]
    subtree_cost_usd: float
    max_usd: Optional[float]
    remaining_usd: Optional[float]
    envelope: Optional[dict[str, Any]]
    last_message: str
    # In a rig: the seat the branch fills and the seats it may spawn.
    seat: Optional[str] = None
    seats: Optional[list[str]] = None
    # Its own graph's revision (None while 0), what it waits for, and the
    # scratch areas it is bound to; see docs/graph.md.
    graph_revision: Optional[int] = None
    depends_on: Optional[list[dict[str, Any]]] = None
    bindings: Optional[list[dict[str, Any]]] = None
    # The paths its parent gave it to own, and the scopes of its ancestors
    # that bound it too, nearest first: a path is in its scope only when all
    # of them cover it. None when there are none.
    owns: Optional[list[str]] = None
    owns_within: Optional[list[list[str]]] = None
    # Its parent left it to the engine to land, and what became of that:
    # {"fixes": turns sent to fix its work, "note": where it landed or why
    # not, "left": True once its parent decides}. None when not.
    land: Optional[bool] = None
    landing: Optional[dict[str, Any]] = None
    review: Optional[dict[str, Any]] = None
    stalled: Optional[bool] = None
    # What its live children (running, waiting, blocked, awaiting plan
    # approval) hold of its budget, how many they are, and what its settled
    # and removed children spent; see docs/delegation.md "Budgets".
    reserved_usd: Optional[float] = None
    reserving_children: Optional[int] = None
    settled_children_usd: Optional[float] = None
    # What the cost limits above it leave it: the least, over its ancestors
    # that have a limit, of that limit less everything the ancestor's tree
    # has spent, and the ancestor holding it. At zero the tree has spent
    # that limit: nothing is spawned below it and the turns running below it
    # stop over budget. None when no ancestor has a limit; see
    # docs/delegation.md "Budgets".
    tree_remaining_usd: Optional[float] = None
    tree_capped_by: Optional[str] = None
    # What its children may run, as harness= names it: the envelope's list,
    # or its own profile when that list is empty ("its own only"). The
    # envelope's "harnesses" here is the same list.
    allowed_harnesses: Optional[list[str]] = None
    # Its connector grant, as stored: the entries its turns' tokens carry
    # ({"connector", "operations", "mode", "confirm"?, "account"?}), and the
    # most a child of its can be given; see docs/connectors.md.
    grants: Optional[list[dict[str, Any]]] = None
    # The check its merge must pass, whether it is its parent's, and the
    # siblings sharing it, which are integrated together with it.
    check: Optional[list[str]] = None
    check_inherited: Optional[bool] = None
    check_shared_with: Optional[list[str]] = None
    # The model its harness runs; None for the harness's default.
    model: Optional[str] = None
    # Its own latest account of what it is doing, from `report_status`:
    # {"state", "summary", "link"?, "at_ms"}. A claim beside `status`, which
    # comes from the protocol; None until the branch reports one. See
    # docs/delegation.md "Self-reported status".
    reported: Optional[dict[str, Any]] = None
    # What its parent asked of the answer it reports, as the spawn gave it:
    # {"schema": {...}, "required": bool}; None when none was asked.
    result_contract: Optional[dict[str, Any]] = None
    # The latest result it reported with `report(text, result=...)`: a JSON
    # value that matched `result_contract` when it has one; None until it
    # reports one. See docs/delegation.md "Result contract".
    result: Optional[Any] = None
    # Where its harness runs ("local", "microsandbox", "substrate",
    # "recipe:NAME"), whether it runs on this host with a private HOME, and
    # what held its harness's writes on its last turn.
    provider: str = "local"
    isolated: bool = False
    guard: Optional[dict[str, Any]] = None
    models: Optional[dict[str, Any]] = None

    @property
    def state(self) -> Optional[str]:
        """The status's state, such as "ready": `status.state`."""
        return self.status.get("state")

    @property
    def running(self) -> bool:
        return self.status.get("state") == "running"

    @property
    def waiting(self) -> bool:
        """Created with prerequisites that have not all settled yet."""
        return self.status.get("state") == "waiting"

    @property
    def settled(self) -> bool:
        """Not running, waiting, blocked, waiting on children or awaiting
        plan approval."""
        return self.status.get("state") not in (
            "running",
            "waiting",
            "blocked",
            "waiting_on_children",
            "awaiting_plan_approval",
        )

    @property
    def aiplex_error_code(self) -> Optional[str]:
        """The AIPlex refusal code recorded on the branch, its status, or its models summary, else None."""
        raw = getattr(self, "_raw", None)
        return _extract_aiplex_error_code(
            None,
            raw if isinstance(raw, dict) else None,
            dict(self.status) if isinstance(self.status, dict) else None,
            self.models,
        )

    @property
    def aiplex_request_id(self) -> Optional[str]:
        """The AIPlex request id recorded on the branch, its status, or its models summary, else None."""
        raw = getattr(self, "_raw", None)
        return _extract_aiplex_request_id(
            raw if isinstance(raw, dict) else None,
            dict(self.status) if isinstance(self.status, dict) else None,
            self.models,
        )

    @property
    def retry_after(self) -> Optional[float]:
        """The `Retry-After` delay in seconds recorded on the branch, its status, or its models summary, else None."""
        raw = getattr(self, "_raw", None)
        return _extract_retry_after(
            raw if isinstance(raw, dict) else None,
            dict(self.status) if isinstance(self.status, dict) else None,
            self.models,
        )


@dataclasses.dataclass
class EventPage:
    branch: str
    events: list[dict[str, Any]]
    next_cursor: int
    total: int

    @property
    def model_calls(self) -> list[ModelCall]:
        """The `ModelCall` entries recorded in this event page, in order."""
        out: list[ModelCall] = []
        for item in self.events:
            if isinstance(item, dict):
                call = _extract_model_call(item)
                if call is not None:
                    out.append(call)
        return out


@dataclasses.dataclass
class Sent:
    name: str
    status: Status


@dataclasses.dataclass
class Steer:
    id: int
    branch: str
    by: str
    text: str
    requested_at_ms: int
    # {"state": "pending" | "written" | "accepted"}; refusals raise.
    # "accepted": it joined the running turn, which delivers it at
    # `boundary`; "written": the harness has not confirmed it yet.
    state: Status
    boundary: Optional[str] = None


@dataclasses.dataclass
class Merged:
    branch: str
    target: str
    previous: str
    commit: str
    # The target already contained the candidate: recorded as merged through
    # `via`, the commit that brought it in.
    already: Optional[bool] = None
    via: Optional[str] = None


@dataclasses.dataclass
class MergedAll:
    target: str
    previous: str
    commit: str
    # Merges stack: each one's `previous` is the merge before it.
    branches: list[Merged]
    # The distinct checks that ran once on the result, as argv lists.
    checks: Optional[list[list[str]]] = None
    # The same, as dicts {check, branches, outcome}: whose check each is.
    check_results: Optional[list[dict[str, Any]]] = None


@dataclasses.dataclass
class CheckReport:
    branch: str
    # The check as an argv list (its own, or inherited from
    # `inherited_from`); None when it has none, and nothing ran.
    check: Optional[list[str]]
    # Its current work as a commit, committed nowhere.
    work: str
    # "passed", "failed", "timed_out", "not_started", or "not_run" when
    # there is no check or the work conflicts with `target`.
    outcome: str
    inherited_from: Optional[str] = None
    # The parent's git branch the work was merged into, as integrate would.
    target: Optional[str] = None
    # The commit the check ran on.
    checked: Optional[str] = None
    conflicts: Optional[list[str]] = None
    output_tail: str = ""
    # Paths the work changes outside the paths the branch owns: integrating
    # it would be refused for them, whatever its check says.
    outside_scope: Optional[list[str]] = None

    @property
    def passed(self) -> bool:
        """Whether integrating the work as it is would get past its check."""
        if self.outside_scope:
            return False
        if self.check is None:
            return not self.conflicts
        return self.outcome == "passed"


@dataclasses.dataclass
class Waited:
    settled: list[Inspection]
    pending: list[str]
    timed_out: Optional[bool] = None


@dataclasses.dataclass
class Cancelled:
    cancelled: list[str]
    # The branch had already stopped, so nothing changed; `note` says what
    # it is and what to do instead. A cancel is never refused for that.
    already: Optional[bool] = None
    note: Optional[str] = None


@dataclasses.dataclass
class Children:
    branch: str
    descendants: list[dict[str, Any]]


@dataclasses.dataclass
class Advice:
    """What to know before picking a harness for a subtask: see `advise`."""

    kind: str
    kind_source: str
    # Where the candidates came from: a fleet entry ("bugfix", "default"),
    # "inventory", or "envelope" for the harnesses you may run.
    entry: str
    # Each {candidate: {harness, model?, effort?}, available, reason?, stats?, expected}.
    candidates: list[dict[str, Any]]
    seed: int
    matched: Optional[list[str]] = None
    # The router's pick among the available candidates, {candidate, reason, ...}.
    pick: Optional[dict[str, Any]] = None
    own: Optional[dict[str, Any]] = None
    remaining_usd: Optional[float] = None
    tree_remaining_usd: Optional[float] = None
    risk_words: Optional[list[str]] = None
    notes: Optional[list[str]] = None


@dataclasses.dataclass
class Graph:
    """A branch's children, the dependencies among them, and its revision."""

    branch: str
    revision: int
    children: list[dict[str, Any]]
    dependencies: list[dict[str, Any]]


@dataclasses.dataclass
class GraphApplied:
    branch: str
    revision: int
    spawned: list[Spawned]
    dependencies: list[dict[str, Any]]


@dataclasses.dataclass
class Delegated:
    """What `delegate` created: the children, in plan order, and what to do next."""

    branch: str
    revision: int
    spawned: list[Spawned]
    dependencies: list[dict[str, Any]]
    # How many entries your shared brief has now.
    brief_entries: int
    # What to do now: usually, end your turn; you are woken when they settle.
    next: str
    # Children already running that were sent the plan's brief.
    steered: Optional[list[str]] = None


@dataclasses.dataclass
class Brief:
    """Your shared brief: what every child you delegate to is given each turn."""

    branch: str
    entries: list[str]
    # Children whose running turn was sent the entry just added.
    steered: Optional[list[str]] = None


@dataclasses.dataclass
class ArtifactRef:
    """An immutable published artifact's provenance; see `docs/storage.md`."""

    id: str
    digest: str
    size: int
    name: str
    media_type: str
    publisher_branch: str
    turn: int
    created_at: int
    labels: dict[str, str]


@dataclasses.dataclass
class ScratchArea:
    name: str
    owner_branch: str
    created_at: int


@dataclasses.dataclass
class ScratchLock:
    name: str
    holder_branch: str
    acquired_at: int


@dataclasses.dataclass
class Message:
    id: int
    from_: str
    to: str
    kind: str
    text: str
    in_reply_to: Optional[int]
    at_ms: int
    delivered: bool
    handoff: Optional[dict[str, Any]] = None
    next_turn: bool = False
    # What the legacy fields do not carry (`docs/messaging.md`): the
    # registered `kind` and its `schema_version`, the `payload`, the
    # `trace` and the `deadline_ms`; None when there is nothing to carry.
    meta: Optional[dict[str, Any]] = None


def _message(value: dict[str, Any]) -> Message:
    # "from" is a Python keyword; the wire field is renamed on the way in.
    return Message(
        id=value["id"],
        from_=value["from"],
        to=value["to"],
        kind=value["kind"],
        text=value["text"],
        in_reply_to=value.get("in_reply_to"),
        at_ms=value["at_ms"],
        delivered=value.get("delivered", False),
        handoff=value.get("handoff"),
        next_turn=value.get("next_turn", False),
        meta=value.get("meta"),
    )


@dataclasses.dataclass
class StatusReport:
    """A branch's own account of its status, as `report_status` recorded it."""

    # "working", "idle", "blocked", "complete" or "failure".
    state: str
    summary: str
    # Milliseconds since the Unix epoch.
    at_ms: int
    link: Optional[str] = None
    # The time-to-live it was given, in seconds, and when it expires; None
    # without one.
    ttl_seconds: Optional[int] = None
    expires_at_ms: Optional[int] = None
    # True once it no longer says what the branch is doing (None while it
    # is current), and why: "ended", "later_turn" or "expired".
    stale: Optional[bool] = None
    stale_because: Optional[str] = None


@dataclasses.dataclass
class Reported:
    report: StatusReport
    # The escalation a "blocked" or "failure" report sent to the parent's
    # inbox (the person's, for a branch with no parent); None for the other
    # states and for a report that repeats the one before it exactly.
    escalation: Optional[Message] = None


@dataclasses.dataclass
class Asked:
    message: Message
    # The reply, once one arrived within `wait`; `None` without a wait, or
    # if it passed with no answer yet.
    answer: Optional[Message]


@dataclasses.dataclass
class Inbox:
    branch: str
    messages: list[Message]
    # Ids of messages steered into your running turn: delivered, but not
    # read until your next step, so unread=True still lists them.
    steered_this_turn: Optional[list[int]] = None


@dataclasses.dataclass
class Obligation:
    """One thing a branch still owes, as `by obligations --json` reports it."""

    kind: str
    branch: str
    about: str
    next: list[str]
    id: Optional[str] = None
    since_ms: Optional[int] = None
    due_ms: Optional[int] = None


@dataclasses.dataclass
class ApprovalAsk:
    """A pending or answered approval ask, as `by approvals --json` reports it."""

    id: str
    branch: str
    turn: int
    subject: str
    about: dict[str, Any]
    created_ms: int
    effect: Optional[str] = None
    resolved: Optional[dict[str, Any]] = None
    request: Optional[Any] = None
    deadline_ms: Optional[int] = None
    answer: Optional[dict[str, Any]] = None

    @property
    def pending(self) -> bool:
        """Whether nobody has answered it yet."""
        return self.answer is None


def _by() -> str:
    return os.environ.get("BRANCHYARD_BY") or "by"


# The JSON `by` printed for this thread's last call, whole:
# `branchyard_client.Delegator` returns it as a Record, which keeps the
# fields the dataclasses here do not name.
_answer = threading.local()


def _run(args: list[str], result_on_failure: bool = False, stdin: Optional[str] = None) -> Any:
    # `stdin`, when given, is what `by` reads on its standard input, such as
    # a prompt too long for a command line (`--prompt-file -`).
    try:
        done = subprocess.run(
            [_by(), args[0], "--json", *args[1:]],
            input=stdin,
            stdin=subprocess.DEVNULL if stdin is None else None,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as error:
        raise BranchyardError("unavailable", f"could not run {_by()}: {error}") from error
    try:
        value = json.loads(done.stdout) if done.stdout.strip() else None
    except json.JSONDecodeError:
        value = None
    if result_on_failure and isinstance(value, dict) and "error" not in value:
        _answer.value = value
        return value
    if done.returncode != 0 or value is None:
        err_obj = value.get("error") if isinstance(value, dict) else None
        if isinstance(err_obj, dict):
            kind = _nonempty_str(err_obj.get("kind")) or _nonempty_str(err_obj.get("code")) or "error"
            message = _nonempty_str(err_obj.get("message")) or _nonempty_str(err_obj.get("reason")) or kind
            detail = err_obj.get("detail")
            detail_dict = detail if isinstance(detail, dict) else None
            raw_next = err_obj.get("next")
            hints = tuple(str(h) for h in raw_next if h is not None) if isinstance(raw_next, list) else ()
            raise error_for_code(
                kind,
                message,
                detail,
                retry_after=_extract_retry_after(err_obj, detail_dict),
                next=hints,
                aiplex_error_code=_extract_aiplex_error_code(kind, err_obj, detail_dict),
                aiplex_request_id=_extract_aiplex_request_id(err_obj, detail_dict),
            )
        detail = done.stderr.strip() or f"exit status {done.returncode}"
        raise BranchyardError("error", f"by {args[0]}: {detail}")
    _answer.value = value
    return value


def _make(cls, value: dict[str, Any]):
    made: dict[str, Any] = {}
    for field in dataclasses.fields(cls):
        if field.name in value:
            made[field.name] = value[field.name]
        elif field.default is dataclasses.MISSING and field.default_factory is dataclasses.MISSING:
            made[field.name] = None
    # A status (and a steer's state) reads as attributes too.
    for key in ("status", "state"):
        found = made.get(key)
        if isinstance(found, dict):
            made[key] = Status(found)
    instance = cls(**made)
    if isinstance(instance, Inspection):
        object.__setattr__(instance, "_raw", dict(value))
    return instance


def spawn(
    prompt: str,
    harness: Optional[str] = None,
    name: Optional[str] = None,
    base: Optional[str] = None,
    budget_usd: Optional[float] = None,
    max_turns: Optional[int] = None,
    max_minutes: Optional[float] = None,
    check: Optional[str] = None,
    max_depth: Optional[int] = None,
    max_children: Optional[int] = None,
    harnesses: Optional[list[str]] = None,
    deny: Optional[list[str]] = None,
    seat: Optional[str] = None,
    depends_on: Optional[list[str]] = None,
    after: Optional[str] = None,
    bindings: Optional[dict[str, str]] = None,
    connectors: Optional[list[str]] = None,
    plan: bool = False,
    model: Optional[str] = None,
    result: Optional[dict[str, Any]] = None,
    why: Optional[str] = None,
    owns: Optional[list[str]] = None,
    land: bool = False,
    review: Union[str, dict[str, Any], None] = None,
) -> Spawned:
    """Create a child branch and start it; returns once it has started.

    `harness="auto"` has the router place the child among the harnesses
    you may delegate to that can run here, by their recorded outcomes for
    the task's kind, preferring one with a free slot (`[usage]
    max_running`); `why` says what decided. A child whose harness is full
    is created waiting and starts when a slot frees (`waiting_for`).

    In a rig, `seat` names the seat to fill: it sets the child's harness,
    limits, check and instructions, and the other arguments may only narrow
    them. `inspect().seats` lists the seats you may spawn.

    With `depends_on` (other children of yours), the child is created
    waiting and starts once each has settled, or, with
    `after="integrated"`, once you integrated each. `bindings` maps scratch
    area names to "read_only" or "exclusive_write". See docs/graph.md.

    `connectors` are the child's connector grants, as `--connector` takes
    them ("github:read", "github:write:issues.*"); they are narrowed to
    yours, and one you hold nothing of is refused. Unset, the child has
    your grant (or its seat's). See docs/connectors.md.

    `max_children` and `harnesses` narrow what the child may delegate;
    `plan=True` has it plan first, read-only, and escalate its plan to you
    (approve_plan or reject_plan).

    `model` is the model the child's harness runs, or a size alias
    ("small", "medium", "large", "extra-large") where it defines one: a
    cheaper one suits mechanical work. Unset, it is the seat's or yours. A
    harness whose driver cannot choose a model refuses it.

    `result` says what shape the child's answer must take:
    `{"schema": {...}, "required": True}`, the schema a JSON Schema using
    only type, properties, required, additionalProperties, items, enum,
    const, minimum, maximum, exclusiveMinimum, exclusiveMaximum, minLength,
    maxLength, pattern, minItems, maxItems, uniqueItems, anyOf, oneOf and
    annotations such as title and description (anything else is refused,
    naming it). `report(text, result=None)` reports no result; a schema
    that accepts null lets a child report `null` through the CLI, MCP or
    HTTP, and you read it back here as `None`. The child answers with `report(text,
    result=...)`, which is refused when the value does not match; you read
    it as `inspect(child).result`, or on each `wait(...)`ed child.
    `required` (default False) refuses a `report` without a result and
    notes in your log a child that ends its turn with none. See
    docs/delegation.md "Result contract".

    `why` is why this harness and model for this subtask, in a few words:
    it is recorded on the child and learned from by the outcome store, so
    ask `advise()` first and say what decided you.

    `owns` are the paths the child owns: files, directories (and all below
    them) or globs such as "tests/parser_*.rs", relative to the repository.
    It is told them every turn, and its changes anywhere else are refused
    when you integrate it; `check(child).outside_scope` lists them first.
    Give siblings disjoint paths and they cannot conflict. See
    docs/delegation.md "Ownership".

    `land=True` leaves the child to the engine to land: once its turn ends
    ready while you wait on your children (end your turn), it is integrated
    into your branch, its check on the merge included, and a child that
    conflicts, fails its check or strays outside `owns` is sent a turn to
    fix that. Your next turn says what landed. See docs/delegation.md
    "Landing".

    `review` has a reviewer read the child's work each time it is ready to
    land, before it lands: a harness ID such as "codex" (ideally another
    vendor's than the child's), or {"harness": ..., "model": ..., "rubric":
    ..., "budget_usd": ...}; `budget_usd` is required when you have a cost
    limit. Its findings are sent to the child as a turn to fix its work.
    Needs `land=True`. See docs/delegation.md "Review".
    """
    reviewer = _review(review)
    options = {
        "--seat": seat,
        "--harness": harness,
        "--name": name,
        "--base": base,
        "--budget-usd": budget_usd,
        "--max-turns": max_turns,
        "--max-minutes": max_minutes,
        "--check": check,
        "--max-depth": max_depth,
        "--max-children": max_children,
        "--harnesses": ",".join(harnesses) if harnesses else None,
        "--deny": ",".join(deny) if deny else None,
        "--depends-on": ",".join(depends_on) if depends_on else None,
        "--after": after,
        "--model": model,
        "--why": why,
    }
    flags: list[str] = []
    for flag, value in options.items():
        if value is not None:
            flags += [flag, str(value)]
    for grant in connectors or []:
        flags += ["--connector", grant]
    for path in owns or []:
        flags += ["--owns", path]
    for scratch, access in (bindings or {}).items():
        flags += ["--bind", f"{scratch}:{access}"]
    if plan:
        flags.append("--plan")
    if land:
        flags.append("--land")
    if reviewer is not None:
        for flag, key in (
            ("--review", "harness"),
            ("--review-model", "model"),
            ("--review-rubric", "rubric"),
            ("--review-budget-usd", "budget_usd"),
        ):
            if reviewer.get(key) is not None:
                flags += [flag, str(reviewer[key])]
    if result is not None:
        if (
            not isinstance(result, dict)
            or "schema" not in result
            or not set(result) <= {"schema", "required", "purpose", "capture"}
        ):
            raise ValueError("result must contain schema and optional required/purpose/capture")
        purpose = result.get("purpose", "report")
        if not isinstance(purpose, str) or purpose not in {"report", "deliverable"}:
            raise ValueError("result purpose must be report or deliverable")
        if "required" in result and not isinstance(result["required"], bool):
            raise ValueError("result required must be a bool")
        if purpose == "deliverable" and not result.get("required", False):
            raise ValueError("a deliverable result requires required=True")
        flags += ["--result-schema", json.dumps(result["schema"])]
        if result.get("required"):
            flags.append("--result-required")
        if purpose == "deliverable":
            flags.append("--result-deliverable")
        if "capture" in result:
            capture = result["capture"]
            if purpose != "deliverable" or not isinstance(capture, dict) or "manifest" not in capture:
                raise ValueError("capture needs a required deliverable and a manifest")
            if not set(capture) <= {"manifest", "max_files", "max_bytes"}:
                raise ValueError("capture contains unknown fields")
            if not isinstance(capture["manifest"], str) or not capture["manifest"]:
                raise ValueError("capture manifest must be a nonempty relative path")
            flags += ["--result-artifacts", capture["manifest"]]
            for key, flag in [
                ("max_files", "--result-artifacts-max-files"),
                ("max_bytes", "--result-artifacts-max-bytes"),
            ]:
                if key in capture:
                    value = capture[key]
                    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
                        raise ValueError("capture " + key + " must be a positive integer")
                    flags += [flag, str(value)]
    # On stdin, so a prompt of any length fits: a command-line argument is
    # limited to 128 KiB on Linux.
    return _make(Spawned, _run(["spawn", *flags, "--prompt-file", "-"], stdin=prompt))


def delegate(
    tasks: list[dict[str, Any]],
    brief: Optional[str] = None,
    land: bool = False,
    review: Union[str, dict[str, Any], None] = None,
) -> Delegated:
    """Hand your engine a plan: several children at once, with the brief they share.

    Each task is a dict as `spawn` takes its arguments over the MCP tool:
    {"prompt": ..., "name": ..., "harness": ..., "owns": [...],
    "depends_on": [...], "after": "integrated", "budget_usd": ...,
    "check": [...], ...}, where `depends_on` may name another task. They
    are created all or none, and those that wait for nothing start at once.
    `brief` (the goal, the conventions, the interfaces between their parts)
    is added to your shared brief before any of them starts, so every
    descendant receives it each turn. Then end your turn: you are woken
    when they have settled. With `land=True` the engine integrates each
    into your branch when it is ready (unblocking `after="integrated"`
    dependents automatically), and `review` reviews each task that names no
    reviewer of its own first, in parallel without consuming `max_children`
    or rig seats. See docs/delegation.md "Plans and the shared brief".
    """
    plan: dict[str, Any] = {"tasks": tasks}
    if brief is not None:
        plan["brief"] = brief
    if land:
        plan["land"] = True
    reviewer = _review(review)
    if reviewer is not None:
        plan["review"] = reviewer
    value = _run(["delegate", "--plan", "-"], stdin=json.dumps(plan))
    made = _make(Delegated, value)
    made.spawned = [_make(Spawned, s) for s in value.get("spawned", [])]
    return made


def _review(review: Union[str, dict[str, Any], None]) -> Optional[dict[str, Any]]:
    """A reviewer as `spawn` and `delegate` take it, as the tools take it."""
    if review is None:
        return None
    if isinstance(review, str):
        return {"harness": review}
    keys = {"harness", "model", "rubric", "budget_usd"}
    if isinstance(review, dict) and "harness" in review and set(review) <= keys:
        return dict(review)
    raise ValueError('review must be a harness ID or {"harness": ..., "model": ..., "rubric": ..., "budget_usd": ...}')


def brief(text: Optional[str] = None) -> Brief:
    """Your shared brief; with `text`, add it as a new entry first.

    Every descendant below you inherits the whole brief each turn; direct
    children running now are sent the new entry. Use it for a decision all
    of them must follow, such as an interface you settled.
    """
    if text is None:
        return _make(Brief, _run(["brief"]))
    return _make(Brief, _run(["brief", "--file", "-"], stdin=text))


def graph(branch: Optional[str] = None) -> Graph:
    """Your graph (or a descendant's): children, dependencies, revision."""
    return _make(Graph, _run(["graph", "show"] + ([branch] if branch else [])))


def apply_graph(edits: list[dict[str, Any]], expected_revision: int) -> GraphApplied:
    """Apply a graph proposal to your children, all or nothing.

    `edits` are dicts tagged by "kind": {"kind": "spawn", "prompt": ...,
    "name": ..., "depends_on": [...], ...}, {"kind": "add_dependency",
    "dependent": ..., "prerequisite": ...} or {"kind": "remove_dependency",
    ...}. `expected_revision` is `graph().revision`; if the graph moved on,
    nothing changes and StaleRevisionError is raised.
    """
    value = _run(["graph", "apply", "--edits", json.dumps(edits), "--expected-revision", str(expected_revision)])
    applied = _make(GraphApplied, value)
    applied.spawned = [_make(Spawned, s) for s in value.get("spawned", [])]
    return applied


def inspect(branch: Optional[str] = None) -> Inspection:
    """A branch's state: your own when `branch` is None, or a descendant's."""
    return _make(Inspection, _run(["inspect"] + ([branch] if branch else [])))


def advise(prompt: str, kind: Optional[str] = None) -> Advice:
    """What to know before picking a harness for a subtask.

    The candidates are your task's fleet entry for the subtask's kind, or
    the harnesses your envelope allows; each says whether it can run here,
    its recorded outcomes for this kind and the success rate the router
    samples around (`expected`, 0.5 with none). `pick` is the router's own
    choice, `remaining_usd` what you may still give children, and `notes`
    what to weigh (no outcomes yet, risk words in the task). `kind`
    overrides the classifier. Nothing runs. Choose with it, then say why in
    `spawn(..., why=...)`.
    """
    args = ["fleet", "advise", prompt]
    if kind is not None:
        args += ["--kind", kind]
    return _make(Advice, _run(args))


def events(branch: Optional[str] = None, cursor: Optional[int] = None, limit: Optional[int] = None) -> EventPage:
    """Recorded events; pass `next_cursor` back as `cursor` to continue."""
    args = ["events"] + ([branch] if branch else [])
    if cursor is not None:
        args += ["--cursor", str(cursor)]
    if limit is not None:
        args += ["--limit", str(limit)]
    return _make(EventPage, _run(args))


def send(branch: str, prompt: Optional[str] = None, retry: bool = False) -> Sent:
    """Start a descendant's next turn with `prompt`.

    With `retry=True` and no prompt, submit again the prompt of its last
    turn that was cut off when the engine running it stopped (its recovery
    note says so); a child whose harness never recorded a session starts a
    fresh one that begins with every prompt it was given.
    The child keeps its existing provisioning. Model and effort edits are
    available through the outside-harness operator client, branchyard_client.
    Raises ValueError if neither `prompt` nor `retry=True` is given, or if
    both are.
    """
    if retry:
        if prompt is not None:
            raise ValueError("retry submits the cut-off turn's own prompt; give no prompt")
        return _make(Sent, _run(["send", branch, "--retry"]))
    if prompt is None:
        raise ValueError("send needs a prompt, or retry=True")
    # On stdin, so a prompt of any length fits beyond Linux's 128 KiB argv cap.
    return _make(Sent, _run(["send", branch, "--prompt-file", "-"], stdin=prompt))


def steer(branch: str, text: str) -> Steer:
    """Add `text` to a descendant's running turn without interrupting it.

    Waits briefly for delivery. Raises NotRunningError when it runs no turn,
    SteerRefusedError when its harness did not take the input, and
    UnsupportedError when its harness cannot take input mid-turn.
    """
    return _make(Steer, _run(["send", branch, "--steer", "--prompt-file", "-"], stdin=text))


def integrate(*branches: str) -> Union[Merged, MergedAll]:
    """Merge finished descendants into your own branch after their check
    passes. One branch returns a Merged; several are merged together, in
    order, all or none, with their check run once on the result, and return
    a MergedAll. A candidate your branch already contains is recorded as
    merged (already=True), not refused. Raises ValueError when no branches
    are named. A failed check raises CheckFailedError: its `checks` name
    every check, the branches it belongs to and how it ended, and when
    siblings sharing it were left out, its `integrate_together` names the
    branches to integrate at once. A check that timed out raises
    CheckTimedOutError, and one that could not start CheckNotStartedError,
    each with the same `checks`."""
    if not branches:
        raise ValueError("name at least one branch to integrate")
    value = _run(["integrate", *branches])
    if len(branches) == 1:
        return _make(Merged, value)
    return MergedAll(
        target=value["target"],
        previous=value["previous"],
        commit=value["commit"],
        branches=[_make(Merged, item) for item in value["branches"]],
        checks=value.get("checks"),
        check_results=value.get("check_results"),
    )


def check(branch: Optional[str] = None) -> CheckReport:
    """Run a branch's check (its own, or the one it inherited) on its
    current work the way integrate would, and integrate nothing: your own
    when `branch` is None, or a descendant's. Its files as they are,
    uncommitted ones included, are merged into its parent's work (its
    uncommitted files too, as integrating snapshots them) in a private
    worktree. A check that fails is a CheckReport whose `passed` is
    False, not an error. Run it on yourself before you finish."""
    value = _run(["check"] + ([branch] if branch else []), result_on_failure=True)
    report = _make(CheckReport, value)
    if report.output_tail is None:
        report.output_tail = ""
    return report


def cancel(branch: str) -> Cancelled:
    """Stop a descendant's turn and every turn running below it."""
    return _make(Cancelled, _run(["cancel", branch]))


def discard(branch: str, reason: Optional[str] = None) -> Inspection:
    """Set a settled descendant aside: it ends `discarded` with `reason`,
    keeps its record and cost, is never integrated, and frees its slot in
    your max_children. A running one is refused: cancel it first."""
    args = ["discard", branch]
    if reason is not None:
        args += ["--reason", reason]
    return _make(Inspection, _run(args))


def children() -> Children:
    """Your branch's descendants."""
    return _make(Children, _run(["children"]))


def ask(text: str, wait: Optional[float] = None, key: Optional[str] = None) -> Asked:
    """Ask your parent (the person, if you have none) a question. Without
    `wait`, returns once it is sent.

    With `wait`, blocks on `by`'s side for up to that many seconds for an
    answer; a wait that passes with no answer yet is not an error, `answer`
    is just `None`: check `inbox()` later, or `ask` again.

    With `key`, asking again with the same key returns the first question
    instead of asking twice; the same key with other text raises DeniedError.
    """
    args = ["ask"]
    if wait is not None:
        args += ["--wait", str(wait)]
    if key is not None:
        args += ["--key", key]
    args += ["--", text]
    value = _run(args)
    return Asked(
        message=_message(value["message"]),
        answer=_message(value["answer"]) if value.get("answer") else None,
    )


def handoff(
    source: str,
    to: str,
    artifacts: Optional[list[str]] = None,
    note: str = "",
    expected: Optional[dict[str, Any]] = None,
) -> Message:
    """Relay a settled result and selected artifacts without starting or steering the recipient."""
    args = ["handoff", "--to", to]
    for artifact in artifacts or []:
        args += ["--artifact", artifact]
    if note:
        args += ["--note", note]
    if expected is not None:
        args += ["--expected-version", json.dumps(expected)]
    return _message(_run([*args, "--", source]))


def report(text: str, result: Optional[Any] = None) -> Message:
    """Report to your parent; no answer is expected.

    `result` is your answer as a JSON value (a dict, list, string, number or
    bool). When your parent gave you a result contract (`inspect().result_contract`)
    it is checked against its schema: a value that does not match raises
    DeniedError naming the path and the rule (`result.files[2]: expected
    string, got number`) and nothing is recorded, and when the contract is
    required a report without one is refused. Your parent reads the latest
    result as `inspect(you).result`.
    """
    args = ["report"]
    if result is not None:
        args += ["--result", json.dumps(result)]
    return _message(_run([*args, "--", text]))


def escalate(text: str) -> Message:
    """Escalate to your parent (the person, if you have none), or, if your
    rig seat's `escalates_to` allows it, an ancestor further up."""
    return _message(_run(["escalate", "--", text]))


def report_status(state: str, summary: str, link: Optional[str] = None, ttl_seconds: Optional[int] = None) -> Reported:
    """State your own status in one line, beside the one Branchyard derives.

    `state` is "working", "idle", "blocked", "complete" or "failure";
    `summary` is at most 280 characters; `link` is an optional http(s) URL;
    `ttl_seconds` an optional time-to-live (whole seconds, 1 to 604800)
    after which the report is shown as stale. It is a claim and changes
    nothing about your branch, and it is not a message: use `report` for
    that. "blocked" and "failure" are also escalated as `escalate` does,
    and the result's `escalation` is that message. Your parent sees
    the latest report as `inspect(...).reported`.
    """
    args = ["report-status"]
    if link is not None:
        args += ["--link", link]
    if ttl_seconds is not None:
        args += ["--ttl", f"{ttl_seconds}s"]
    args += ["--", state, summary]
    value = _run(args)
    escalation = value.get("escalation")
    return Reported(
        report=_make(StatusReport, value["report"]),
        escalation=_message(escalation) if escalation else None,
    )


def answer(message_id: int, text: str) -> Message:
    """Answer a message (usually a question) from one of your own
    descendants."""
    return _message(_run(["answer", str(message_id), "--", text]))


def approve_plan(branch: str, edited: Optional[str] = None) -> Sent:
    """Approve a descendant's plan that awaits approval, as proposed or with
    `edited` in its place, and start the turn that carries it out."""
    if edited is None:
        return _make(Sent, _run(["plan", "approve", "--", branch]))
    import tempfile

    with tempfile.NamedTemporaryFile("w", suffix=".md", delete=False) as file:
        file.write(edited)
    try:
        return _make(Sent, _run(["plan", "approve", "--file", file.name, "--", branch]))
    finally:
        os.unlink(file.name)


def reject_plan(branch: str, reason: Optional[str] = None, replan: bool = False) -> Sent:
    """Reject a descendant's plan: it ends, or with `replan=True` it plans
    again, read-only, with `reason`."""
    args = ["plan", "reject"]
    if reason is not None:
        args += ["--reason", reason]
    if replan:
        args.append("--replan")
    return _make(Sent, _run([*args, "--", branch]))


def inbox(unread: bool = False) -> Inbox:
    """Every message addressed to you, oldest first; `unread=True` for only
    what has not yet been delivered to a turn."""
    args = ["inbox"] + (["--unread"] if unread else [])
    value = _run(args)
    return Inbox(
        branch=value["branch"],
        messages=[_message(m) for m in value["messages"]],
        steered_this_turn=value.get("steered_this_turn"),
    )


def message(
    to: str,
    text: str,
    kind: Optional[str] = None,
    payload: Optional[Any] = None,
    key: Optional[str] = None,
    deadline: Optional[float] = None,
) -> Message:
    """Message a sibling, another child of your parent. It waits in the
    sibling's inbox and is given to it when its next turn starts; it never
    interrupts a running turn.

    `kind` names a registered message kind (`note` without one) whose schema
    checks `payload`, a JSON value; a payload that does not match raises
    DeniedError naming the path and the rule, and so does a recipient that
    is not a sibling. A repeat with the same `key` returns the first message.

    With `deadline` (seconds from now), a message the sibling has not read
    by then is not given to it: it is marked delivered and a warning naming
    it goes on the sibling's log. A sibling that already has 32 unread peer
    messages refuses another (DeniedError).
    """
    args = ["message"]
    if kind is not None:
        args += ["--kind", kind]
    if payload is not None:
        args += ["--payload", json.dumps(payload)]
    if key is not None:
        args += ["--key", key]
    if deadline is not None:
        args += ["--deadline", str(deadline)]
    return _message(_run([*args, "--", to, text]))


def obligations(branch: Optional[str] = None) -> list[Obligation]:
    """What is still owed in this repository, or for `branch` and its
    descendants: pending approvals, unknown or staged effects, lost turns
    or engines, blocked or waiting children, parked parents, and undo
    windows, each with the commands that deal with it."""
    args = ["obligations"] + ([branch] if branch else [])
    return [_make(Obligation, item) for item in _run(args)]


def answer_approval(id: str, allow: bool = True, reason: Optional[str] = None) -> ApprovalAsk:
    """Answer a pending approval ask `id` from a descendant (or, outside a
    harness, in this repository): `allow=True` allows it, `allow=False`
    denies it, with an optional `reason` recorded alongside the answer."""
    args = ["approvals", "allow" if allow else "deny"]
    if reason is not None:
        args += ["--reason", reason]
    args += ["--", id]
    return _make(ApprovalAsk, _run(args))


def _wait(branches: list[str], any_: bool, timeout: Optional[float]) -> Waited:
    args = ["wait", *branches]
    if any_:
        args.append("--any")
    if timeout is not None:
        args += ["--timeout", str(timeout)]
    value = _run(args, result_on_failure=True)
    waited = Waited(
        settled=[_make(Inspection, item) for item in value.get("settled", [])],
        pending=list(value.get("pending", [])),
        timed_out=value.get("timed_out"),
    )
    if waited.timed_out:
        raise RunningError("running", f"still running after {timeout}s: {', '.join(waited.pending)}")
    return waited


def wait_any(*branches: str, timeout: Optional[float] = None) -> Waited:
    """Block until the first of `branches` (default: your children still
    running) settles; RunningError after `timeout` seconds. It waits on the
    engine's notifications, not by polling."""
    return _wait(list(branches), True, timeout)


def wait_all(*branches: str, timeout: Optional[float] = None) -> Waited:
    """Block until all of `branches` (default: your children still running)
    have settled; RunningError after `timeout` seconds."""
    return _wait(list(branches), False, timeout)


def wait(branch: str, timeout: Optional[float] = None) -> Inspection:
    """Wait until `branch` is neither running nor waiting (for its
    prerequisites or on its children) and return its inspection;
    RunningError after `timeout` seconds. The wait is the engine's
    (`by wait`): it wakes on the branch's notifications, not by polling."""
    return _wait([branch], False, timeout).settled[0]


def publish(
    path: str, name: Optional[str] = None, labels: Optional[dict[str, str]] = None, media_type: Optional[str] = None
) -> ArtifactRef:
    """Publish the file at `path` as a new immutable artifact of your
    branch, content-addressed by its digest (the blake3 hash of its bytes,
    in hex), with `media_type` (default application/octet-stream).
    Ancestors and descendants of your branch can read it; a sibling needs
    share_artifact.
    """
    args = ["artifact", "publish", path]
    if name is not None:
        args += ["--name", name]
    if media_type is not None:
        args += ["--media-type", media_type]
    for key, value in (labels or {}).items():
        args += ["--label", f"{key}={value}"]
    return _make(ArtifactRef, _run(args))


def list_artifacts() -> list[ArtifactRef]:
    """Every artifact you may read."""
    return [_make(ArtifactRef, item) for item in _run(["artifact", "list"])]


def get_artifact(artifact_id: str, out: str) -> ArtifactRef:
    """Copy an artifact's bytes to `out`, checked against its digest."""
    return _make(ArtifactRef, _run(["artifact", "get", artifact_id, "--out", out]))


def share_artifact(artifact_id: str, to: str) -> None:
    """Share an artifact you may read with branch `to`."""
    _run(["artifact", "share", artifact_id, "--to", to])


def create_scratch(name: str) -> ScratchArea:
    """Create scratch area `name`, owned by your branch, visible to your
    ancestors and descendants at BRANCHYARD_SCRATCH_<NAME>.
    """
    return _make(ScratchArea, _run(["scratch", "create", name]))


def list_scratch() -> list[ScratchArea]:
    """Every scratch area you may reach."""
    return [_make(ScratchArea, item) for item in _run(["scratch", "list"])]


def share_scratch(name: str, to: str) -> None:
    """Share scratch area `name` with branch `to`."""
    _run(["scratch", "share", name, "--to", to])


def lock_scratch(name: str) -> ScratchLock:
    """Acquire scratch area `name`'s writer lock for your branch."""
    return _make(ScratchLock, _run(["scratch", "lock", name]))


def unlock_scratch(name: str) -> None:
    """Release scratch area `name`'s lock if your branch holds it."""
    _run(["scratch", "unlock", name])


def skills_list(*, source: Optional[str] = None, state: Optional[str] = None) -> dict[str, Any]:
    """List skills visible in this repository (`by skills list --json`)."""
    args = ["skills", "list"]
    if source is not None:
        args += ["--source", source]
    if state is not None:
        args += ["--state", state]
    return dict(_run(args))


def skills_pull(
    name: str,
    *,
    version: Optional[str] = None,
    digest: Optional[str] = None,
    backend: Optional[str] = None,
) -> dict[str, Any]:
    """Pull and verify a shared AIPlex skill bundle (`by skills pull --json`)."""
    args = ["skills", "pull", name]
    if version is not None:
        args += ["--version", version]
    if digest is not None:
        args += ["--digest", digest]
    if backend is not None:
        args += ["--backend", backend]
    return dict(_run(args))


def skills_publish(
    path: str,
    *,
    name: Optional[str] = None,
    version: str = "0.1.0",
    visibility: str = "private",
    group: Optional[str] = None,
    agent: Optional[str] = None,
    shares: Optional[list[str]] = None,
    backend: Optional[str] = None,
) -> dict[str, Any]:
    """Validate and publish a local skill directory to AIPlex (`by skills publish --json`)."""
    args = ["skills", "publish", path, "--version", version, "--visibility", visibility]
    if name is not None:
        args += ["--name", name]
    if group is not None:
        args += ["--group", group]
    if agent is not None:
        args += ["--agent", agent]
    for share in shares or ():
        args += ["--share", share]
    if backend is not None:
        args += ["--backend", backend]
    return dict(_run(args))


def skills_share(
    name: str,
    *,
    visibility: Optional[str] = None,
    grants: Optional[list[str]] = None,
    backend: Optional[str] = None,
) -> dict[str, Any]:
    """Update visibility and grants for an AIPlex skill (`by skills share --json`)."""
    args = ["skills", "share", name]
    if visibility is not None:
        args += ["--visibility", visibility]
    for grant in grants or ():
        args += ["--grant", grant]
    if backend is not None:
        args += ["--backend", backend]
    return dict(_run(args))


def skills_fork(
    name: str,
    new_name: str,
    *,
    version: Optional[str] = None,
    visibility: Optional[str] = None,
    backend: Optional[str] = None,
) -> dict[str, Any]:
    """Fork a shared AIPlex skill and pull it locally (`by skills fork --json`)."""
    args = ["skills", "fork", name, new_name]
    if version is not None:
        args += ["--version", version]
    if visibility is not None:
        args += ["--visibility", visibility]
    if backend is not None:
        args += ["--backend", backend]
    return dict(_run(args))

