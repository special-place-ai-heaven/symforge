//! Exhaustive explicit-state model of the SymForge 13.1.4 index-load fix
//! (PR #1010, b69fe7e7) and of the pre-fix v13.1.3 behaviour.
//!
//! The model is separate from product code: it links nothing from the library
//! and needs no seam. It is a hand-rolled BFS over the reachable state graph
//! plus a fair-cycle check for liveness. There is no Java/TLC on the box, which
//! is why the check is written in Rust and runs under cargo test.
//!
//! TLA+-style header (for mapping to LESLIE's ruling SF-ROBUST-RACE-MODEL-L1):
//!
//!   CONSTANTS Projects = {P, B}      \* P = default project, B = other checkout
//!             MaxReloads = 2, Batches = 2, Worker = 1 (batched pool)
//!   RULES     V1314 | V1313 | CallerGivesUp | NoGateNoReload
//!             | NeverFinishBatch | NoJoin | BlockUntilCommit
//!             | SnapshotWhileGate
//!
//!   ACTORS
//!     DefaultLoader   P cold load: runs Batches pool batches; each batch ends
//!                     with the pool (Yield); the last batch is the COMMIT
//!                     (snapshot swap). Between batches P may stall forever.
//!     Front           stdio readiness gate (deferred_stdio.rs).
//!                     V1313: holds a B add while P is Loading.
//!                     V1314: dispatches B add at once (routed, add=true).
//!     Timeout         readiness_wait expiry: a held B add gets TOO_LATE.
//!     AddB            B add dispatched -> B loads in Batches batches -> answered.
//!     ReloadP         explicit reload / add of P (index_folder on P):
//!                     V1314 (shipped daemon.rs:2238-2253): gate.try_write +
//!                     loading/reload-lock check; if P is busy the
//!                     call returns INDEX_FOLDER_LOADING and the server records
//!                     NOTHING. The request stays owed by the caller.
//!                     NoGateNoReload / V1313: starts a second build of P.
//!     Caller          re-issues an owed reload of P (bounded: the owed flag is
//!                     kept per request, at most MaxReloads requests).
//!                     CallerGivesUp: the caller stops after one Busy answer,
//!                     but the request is still counted as owed.
//!     FirstAddP       index_folder add of P. During a cold load it is answered
//!                     INDEX_FOLDER_LOADING, does not join, and is not answered
//!                     at commit. It never observes a partial publish. After a
//!                     Ready fresh load it is answered from the snapshot only
//!                     while the write gate is free. While that gate is held
//!                     the add is INDEX_FOLDER_LOADING, fadd_snap stays false,
//!                     and it is not Answered.
//!                     NoJoin: the add is dropped.
//!                     BlockUntilCommit: the add blocks until that load commits.
//!                     SnapshotWhileGate: while the gate is held the add is
//!                     answered from the snapshot.
//!     ReadP           targeted read of P. It may wait until publication.
//!                     Busy if the gate is write-held or P has no complete
//!                     snapshot yet, else the last complete snapshot.
//!                     LIMIT: the model has no partial-read outcome, so S4
//!                     checks that Snapshot is returned only after a commit.
//!     Pool            1 worker; a batch of P or B runs only while it holds it.
//!                     NeverFinishBatch: a P batch that holds the worker never
//!                     ends (the worker is never released).
//!
//!   STATE
//!     p_started, p_left, p_holds_pool, p_done, p_running (builds of P),
//!     p_starts, p_done_mask (completed builds by start number),
//!     gate_w (index_folder holds the gate for write during its inline build),
//!     reload_waiting (a reload blocked on BackgroundLoad.reload),
//!     b = {Idle, Held, TimedOut, Dispatched, Done}, b_left, b_holds_pool,
//!     fadd = {None, Joined, Answered, Dropped, Loading}, fadd_during_load,
//!     fadd_snap (a complete P snapshot existed when the first add was answered),
//!     read = {None, Snapshot, Busy},
//!     reloads[<=2] = {issued, owed, at = start count of P at issue time}.
//!
//!   PROPERTIES
//!     S1 safety   p loading / b = Held is never true (front never holds a
//!                 call aimed at another project while the default loads).
//!     S2 safety   p_running <= 1 (no two concurrent builds of one project).
//!     S3 liveness ASSUMPTION: the caller keeps retrying on
//!                 INDEX_FOLDER_LOADING. Every reload request of P issued at
//!                 start count t that is still owed is followed by a completed
//!                 build of P whose start number is > t.
//!                 Fairness: weak fairness on the pool, P builds, and the Caller.
//!     S4 safety   the non-blocking index_folder add does not observe a
//!                 partial publish while the write gate is held. A targeted
//!                 read is a separate allowance and may wait until publication.
//!                 Snapshot is returned only after a commit.
//!     FA safety   an index_folder add of P during cold load is answered
//!                 INDEX_FOLDER_LOADING and never observes a partial publish.
//!                 It does not join, and it is not answered at commit.
//!                 fadd_during_load => fadd = Loading, and that answer has
//!                 no snapshot.
//!     FA liveness fadd_during_load ~> fadd = Loading (fairness: pool, P).
//!     LB liveness b in {Dispatched, Held, TimedOut} ~> b = Done.
//!                 Fairness: weak fairness on B's load and the pool ONLY.
//!     LD liveness TRUE ~> P Ready. Fairness: pool + DefaultLoader.
//!     DEADLOCK    every state with no successors is legitimately done (P
//!                 Ready, no build running, B answered, first add answered,
//!                 read done, no owed reload). Any other successor-less state
//!                 is a deadlock. Checked on the graph BEFORE stutter loops
//!                 are added, and stutter loops are added only to done states.
//!
//!   OUTCOMES  Answered-from-snapshot (Snapshot), Busy/Loading (Busy),
//!             COMMITTED (snapshot swap at last batch), owed (caller retries),
//!             TOO_LATE (TimedOut).
//!
//!   MUTANTS   each mutant is expected to break its own property:
//!             V1313 -> S1, NoGateNoReload -> S2, CallerGivesUp -> S3,
//!             NeverFinishBatch -> DEADLOCK, NoJoin -> FA,
//!             BlockUntilCommit -> FA, SnapshotWhileGate -> S4.

use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rules {
    V1314,
    V1313,
    CallerGivesUp,
    NoGateNoReload,
    NeverFinishBatch,
    NoJoin,
    /// Add of P during cold load blocks until that load commits.
    BlockUntilCommit,
    /// Ready add returns a snapshot while the write gate is held.
    SnapshotWhileGate,
}

impl Rules {
    /// v13.1.4 gate + reload-lock protocol (kept by every v13.1.4 mutant).
    fn guarded(self) -> bool {
        !matches!(self, Rules::V1313 | Rules::NoGateNoReload)
    }
    /// Batched pool sharing (indexing_batches) exists from v13.1.4 on.
    fn batched(self) -> bool {
        self != Rules::V1313
    }
}

const BATCHES: u8 = 2;
const MAX_RELOADS: usize = 2;
/// Busy answers a caller accepts before CallerGivesUp stops retrying.
const GIVE_UP_AFTER: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum B {
    Idle,
    Held,
    TimedOut,
    Dispatched,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FAdd {
    None,
    Joined,
    Answered,
    Dropped,
    /// index_folder add answered INDEX_FOLDER_LOADING. No snapshot.
    Loading,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Read {
    None,
    Snapshot,
    Busy,
    /// Targeted read allowed to wait until a snapshot is published.
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Reload {
    issued: bool,
    /// The caller still owes a retry of this request (it was answered Busy).
    owed: bool,
    tries: u8,
    at: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct State {
    p_started: bool,
    p_left: u8,
    p_holds_pool: bool,
    p_done: bool,
    p_running: u8,
    p_starts: u8,
    p_done_mask: u16,
    gate_w: bool,
    reload_waiting: bool,
    b: B,
    b_left: u8,
    b_holds_pool: bool,
    fadd: FAdd,
    fadd_during_load: bool,
    fadd_snap: bool,
    read: Read,
    reloads: [Reload; MAX_RELOADS],
}

impl State {
    fn init() -> Self {
        State {
            p_started: false,
            p_left: 0,
            p_holds_pool: false,
            p_done: false,
            p_running: 0,
            p_starts: 0,
            p_done_mask: 0,
            gate_w: false,
            reload_waiting: false,
            b: B::Idle,
            b_left: 0,
            b_holds_pool: false,
            fadd: FAdd::None,
            fadd_during_load: false,
            fadd_snap: false,
            read: Read::None,
            reloads: [Reload {
                issued: false,
                owed: false,
                tries: 0,
                at: 0,
            }; MAX_RELOADS],
        }
    }
    fn p_loading(&self) -> bool {
        self.p_started && !self.p_done
    }
    fn p_building(&self) -> bool {
        self.p_running > 0
    }
    fn pool_free(&self) -> bool {
        !self.p_holds_pool && !self.b_holds_pool
    }
    fn start_p_build(&mut self) {
        self.p_running += 1;
        self.p_starts += 1;
        self.p_left = BATCHES;
        self.p_holds_pool = false;
    }
    /// Commit point: the snapshot swap at the end of the last batch.
    fn commit_p(&mut self, rules: Rules) {
        self.p_running -= 1;
        self.p_done_mask |= 1 << self.p_starts;
        self.p_holds_pool = false;
        self.gate_w = false;
        if self.fadd == FAdd::Joined {
            self.fadd = FAdd::Answered;
            self.fadd_snap = true;
        }
        if self.reload_waiting {
            // The blocked reload now owns BackgroundLoad.reload and rebuilds.
            self.reload_waiting = false;
            self.start_p_build();
            self.gate_w = rules.guarded();
        }
    }
    fn reload_satisfied(&self, r: &Reload) -> bool {
        // Some completed build has start number > r.at.
        (r.at + 1..16).any(|k| self.p_done_mask & (1 << k) != 0)
    }
    /// Legitimately done: P Ready, no build running, B answered, first add
    /// answered, read done, no reload still owed by the caller.
    fn done(&self) -> bool {
        self.p_done
            && self.p_running == 0
            && !self.reload_waiting
            && matches!(self.b, B::Done | B::TimedOut)
            && matches!(self.fadd, FAdd::Answered | FAdd::Dropped | FAdd::Loading)
            && matches!(self.read, Read::Snapshot | Read::Busy)
            && self.reloads.iter().all(|r| r.issued && !r.owed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actor {
    Default,
    Pool,
    BLoad,
    Caller,
    Env,
}

fn successors(s: &State, rules: Rules) -> Vec<(State, &'static str, Actor)> {
    let mut out = Vec::new();
    let mut push = |n: State, label: &'static str, actor: Actor| out.push((n, label, actor));

    // DefaultLoader starts P's cold load.
    if !s.p_started {
        let mut n = *s;
        n.p_started = true;
        n.start_p_build();
        push(n, "DefaultLoader: P cold load starts", Actor::Default);
    }
    // Pool grants the worker to P.
    if s.p_building() && s.p_left > 0 && !s.p_holds_pool && s.pool_free() {
        let mut n = *s;
        n.p_holds_pool = true;
        push(n, "Pool: worker granted to P", Actor::Pool);
    }
    // A P batch ends. NeverFinishBatch: it never does, the worker stays held.
    if s.p_holds_pool && rules != Rules::NeverFinishBatch {
        if s.p_left > 1 {
            let mut n = *s;
            n.p_left -= 1;
            if rules.batched() {
                n.p_holds_pool = false; // yield between batches
            }
            push(n, "Pool: P batch done, worker yielded", Actor::Pool);
        } else {
            let mut n = *s;
            n.p_left = 0;
            n.commit_p(rules);
            push(n, "Pool: P last batch, COMMIT snapshot swap", Actor::Pool);
        }
    }
    // NoGateNoReload: a concurrent second build of P has no batch counter of
    // its own once the first build committed; it still finishes.
    if s.p_running > 0 && s.p_left == 0 && !s.p_holds_pool {
        let mut n = *s;
        n.commit_p(rules);
        push(
            n,
            "Pool: overlapping build of P COMMIT snapshot swap",
            Actor::Pool,
        );
    }
    // P becomes Ready once its cold load committed and no build of P runs.
    if s.p_started && !s.p_done && (s.p_done_mask & !1) != 0 && s.p_running == 0 {
        let mut n = *s;
        n.p_done = true;
        push(n, "DefaultLoader: P Ready", Actor::Default);
    }

    // Front: B add arrives.
    if s.b == B::Idle {
        let mut n = *s;
        if rules == Rules::V1313 && s.p_loading() {
            n.b = B::Held;
            push(
                n,
                "Front(v13.1.3): B add HELD while default Loading",
                Actor::Env,
            );
        } else {
            n.b = B::Dispatched;
            n.b_left = BATCHES;
            push(n, "Front: B add dispatched", Actor::Env);
        }
    }
    // v13.1.3: held call released only once the default is Ready.
    if s.b == B::Held && !s.p_loading() {
        let mut n = *s;
        n.b = B::Dispatched;
        n.b_left = BATCHES;
        push(
            n,
            "Front(v13.1.3): default Ready, held B add dispatched",
            Actor::Default,
        );
    }
    // readiness_wait expiry.
    if s.b == B::Held {
        let mut n = *s;
        n.b = B::TimedOut;
        push(
            n,
            "Timeout: readiness_wait expired, B add TOO_LATE",
            Actor::Env,
        );
    }
    // Pool grants the worker to B, B batches.
    if matches!(s.b, B::Dispatched) && s.b_left > 0 && !s.b_holds_pool && s.pool_free() {
        let mut n = *s;
        n.b_holds_pool = true;
        push(n, "Pool: worker granted to B", Actor::Pool);
    }
    if s.b_holds_pool {
        let mut n = *s;
        n.b_left -= 1;
        if n.b_left == 0 {
            n.b = B::Done;
            n.b_holds_pool = false;
            push(
                n,
                "BLoad: B last batch, COMMIT, B add answered",
                Actor::BLoad,
            );
        } else {
            if rules.batched() {
                n.b_holds_pool = false;
            }
            push(n, "Pool: B batch done", Actor::BLoad);
        }
    }

    // ReloadP: explicit reload / add of P, at most MAX_RELOADS.
    if s.p_started
        && !s.reload_waiting
        && let Some(slot) = s.reloads.iter().position(|r| !r.issued)
    {
        let mut n = *s;
        n.reloads[slot] = Reload {
            issued: true,
            owed: false,
            tries: 0,
            at: s.p_starts,
        };
        if rules.guarded() {
            let busy = s.gate_w || s.p_loading() || s.p_building();
            if busy {
                // Shipped: INDEX_FOLDER_LOADING, nothing recorded server-side.
                n.reloads[slot].owed = true;
                push(
                    n,
                    "ReloadP: P busy, INDEX_FOLDER_LOADING, nothing recorded",
                    Actor::Env,
                );
            } else {
                n.start_p_build();
                n.gate_w = true;
                push(n, "ReloadP: gate acquired, inline build of P", Actor::Env);
            }
        } else if s.p_building() && rules == Rules::NoGateNoReload {
            // No gate and no reload lock: a second build of P starts.
            n.p_running += 1;
            n.p_starts += 1;
            push(
                n,
                "ReloadP(no gate): second concurrent build of P",
                Actor::Env,
            );
        } else if s.p_building() {
            // v13.1.3: waits on the running build, then rebuilds.
            n.reload_waiting = true;
            push(
                n,
                "ReloadP(v13.1.3): waits for running build of P",
                Actor::Env,
            );
        } else {
            n.start_p_build();
            push(n, "ReloadP: inline build of P", Actor::Env);
        }
    }

    // Caller: retries an owed reload of P.
    if rules.guarded() {
        for slot in 0..MAX_RELOADS {
            let r = s.reloads[slot];
            if !r.owed {
                continue;
            }
            let mut n = *s;
            let busy = s.gate_w || s.p_loading() || s.p_building();
            if busy {
                n.reloads[slot].tries = r.tries.saturating_add(1).min(GIVE_UP_AFTER);
                if rules == Rules::CallerGivesUp && n.reloads[slot].tries >= GIVE_UP_AFTER {
                    n.reloads[slot].owed = false;
                    push(
                        n,
                        "Caller(gives up): Busy again, retry abandoned",
                        Actor::Caller,
                    );
                } else if n.reloads[slot].tries != r.tries {
                    push(
                        n,
                        "Caller: retries owed reload of P, Busy again",
                        Actor::Caller,
                    );
                }
            } else {
                n.reloads[slot].owed = false;
                n.start_p_build();
                n.gate_w = true;
                push(
                    n,
                    "Caller: retries owed reload of P, build of P started",
                    Actor::Caller,
                );
            }
        }
    }

    // FirstAddP.
    if s.fadd == FAdd::None && s.p_started {
        let mut n = *s;
        if s.p_building() && !s.p_done {
            n.fadd_during_load = true;
            if rules == Rules::NoJoin {
                n.fadd = FAdd::Dropped;
                push(
                    n,
                    "FirstAddP(no join): add during cold load dropped",
                    Actor::Env,
                );
            } else if rules == Rules::BlockUntilCommit {
                n.fadd = FAdd::Joined;
                push(n, "FirstAddP: blocks until commit", Actor::Env);
            } else {
                n.fadd = FAdd::Loading;
                n.fadd_snap = false;
                push(
                    n,
                    "FirstAddP: INDEX_FOLDER_LOADING, does not join, no partial publish",
                    Actor::Env,
                );
            }
        } else if s.p_done && s.gate_w {
            if rules == Rules::SnapshotWhileGate {
                n.fadd = FAdd::Answered;
                n.fadd_snap = (s.p_done_mask & !1) != 0;
                push(
                    n,
                    "FirstAddP: answered from snapshot while the write gate is held",
                    Actor::Env,
                );
            } else {
                n.fadd = FAdd::Loading;
                n.fadd_snap = false;
                push(
                    n,
                    "FirstAddP: write gate held, INDEX_FOLDER_LOADING, no snapshot",
                    Actor::Env,
                );
            }
        } else if s.p_done {
            n.fadd = FAdd::Answered;
            n.fadd_snap = (s.p_done_mask & !1) != 0;
            push(
                n,
                "FirstAddP: P Ready, write gate free, answered from snapshot",
                Actor::Env,
            );
        }
    }

    // ReadP: targeted read, try_read.
    if s.read == Read::None && s.p_started {
        let mut n = *s;
        if s.gate_w || (s.p_done_mask & !1) == 0 {
            n.read = Read::Busy;
            push(n, "ReadP: try_read -> Busy/Loading", Actor::Env);
        } else {
            n.read = Read::Snapshot;
            push(n, "ReadP: last complete snapshot", Actor::Env);
        }
    }
    // A targeted read may wait until publication instead of returning at once.
    if s.read == Read::None && s.p_started && (s.p_done_mask & !1) == 0 {
        let mut n = *s;
        n.read = Read::Waiting;
        push(n, "ReadP: waits until publication", Actor::Env);
    }
    if s.read == Read::Waiting && (s.p_done_mask & !1) != 0 {
        let mut n = *s;
        n.read = Read::Snapshot;
        push(n, "ReadP: publication, last complete snapshot", Actor::Env);
    }
    out
}

struct Graph {
    states: Vec<State>,
    labels: Vec<&'static str>,
    parent: Vec<usize>,
    edges: Vec<Vec<(usize, Actor)>>,
    /// True if the state had no successors before stutter loops were added.
    dead_end: Vec<bool>,
}

fn explore(rules: Rules) -> Graph {
    let mut g = Graph {
        states: vec![State::init()],
        labels: vec!["init"],
        parent: vec![0],
        edges: vec![Vec::new()],
        dead_end: vec![false],
    };
    let mut index = HashMap::new();
    index.insert(State::init(), 0usize);
    let mut queue = VecDeque::from([0usize]);
    while let Some(i) = queue.pop_front() {
        let s = g.states[i];
        for (n, label, actor) in successors(&s, rules) {
            let j = match index.get(&n) {
                Some(&j) => j,
                None => {
                    let j = g.states.len();
                    index.insert(n, j);
                    g.states.push(n);
                    g.labels.push(label);
                    g.parent.push(i);
                    g.edges.push(Vec::new());
                    g.dead_end.push(false);
                    queue.push_back(j);
                    j
                }
            };
            g.edges[i].push((j, actor));
        }
        if g.edges[i].is_empty() {
            g.dead_end[i] = true;
            // Only a legitimately done state stutters, so liveness sees it as
            // a cycle. Any other successor-less state stays a deadlock.
            if s.done() {
                g.edges[i].push((i, Actor::Env));
            }
        }
    }
    g
}

fn trace(g: &Graph, mut i: usize) -> String {
    let mut path = vec![i];
    while g.parent[i] != i {
        i = g.parent[i];
        path.push(i);
    }
    path.reverse();
    let mut out = String::new();
    for (k, &i) in path.iter().enumerate() {
        let s = &g.states[i];
        out.push_str(&format!(
            "  {k}: {} | P started={} left={} running={} done={} gate_w={} | B {:?} | fadd {:?} read {:?} | owed {:?}\n",
            g.labels[i],
            s.p_started,
            s.p_left,
            s.p_running,
            s.p_done,
            s.gate_w,
            s.b,
            s.fadd,
            s.read,
            s.reloads.iter().map(|r| r.owed).collect::<Vec<_>>()
        ));
    }
    out
}

/// Shortest counterexample to a safety predicate, if any (parents are BFS parents).
fn safety_violation(g: &Graph, bad: impl Fn(&State) -> bool) -> Option<String> {
    g.states.iter().position(bad).map(|i| trace(g, i))
}

fn deadlock(g: &Graph) -> Option<String> {
    g.states
        .iter()
        .enumerate()
        .position(|(i, _)| g.dead_end[i] && !g.states[i].done())
        .map(|i| trace(g, i))
}

/// FirstAddP went from unanswered to Answered with a snapshot in a state
/// whose write gate was already held. A later reload may hold the gate after
/// a gate-free snapshot answer; that later state is not this edge.
fn add_answered_under_gate(g: &Graph) -> Option<String> {
    for (i, edges) in g.edges.iter().enumerate() {
        let prev = &g.states[i];
        if prev.fadd != FAdd::None || !prev.gate_w {
            continue;
        }
        for &(j, _) in edges {
            let s = &g.states[j];
            if s.fadd == FAdd::Answered && s.gate_w && s.fadd_snap {
                return Some(format!(
                    "the add answered from a snapshot while the write gate was held\n{}",
                    trace(g, j)
                ));
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Live {
    Reload(usize),
    BAnswered,
    PReady,
    FirstAdd,
}

fn holds(s: &State, p: Live) -> bool {
    match p {
        Live::Reload(k) => !s.reloads[k].issued || s.reload_satisfied(&s.reloads[k]),
        Live::BAnswered => s.b == B::Idle || s.b == B::Done,
        Live::PReady => s.p_done,
        Live::FirstAdd => !s.fadd_during_load || s.fadd == FAdd::Loading,
    }
}

/// Tarjan SCC, iterative.
fn sccs(nodes: &[usize], adj: &dyn Fn(usize) -> Vec<usize>) -> Vec<Vec<usize>> {
    let mut index: HashMap<usize, usize> = HashMap::new();
    let mut low: HashMap<usize, usize> = HashMap::new();
    let mut on: HashMap<usize, bool> = HashMap::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    let mut counter = 0;
    for &root in nodes {
        if index.contains_key(&root) {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        index.insert(root, counter);
        low.insert(root, counter);
        counter += 1;
        stack.push(root);
        on.insert(root, true);
        while let Some(top) = work.len().checked_sub(1) {
            let v = work[top].0;
            let succ = adj(v);
            if work[top].1 < succ.len() {
                let w = succ[work[top].1];
                work[top].1 += 1;
                if let std::collections::hash_map::Entry::Vacant(e) = index.entry(w) {
                    e.insert(counter);
                    low.insert(w, counter);
                    counter += 1;
                    stack.push(w);
                    on.insert(w, true);
                    work.push((w, 0));
                } else if *on.get(&w).unwrap_or(&false) {
                    let lw = index[&w];
                    let lv = low[&v];
                    low.insert(v, lv.min(lw));
                }
            } else {
                work.pop();
                if let Some(&(u, _)) = work.last() {
                    let lv = low[&v];
                    let lu = low[&u];
                    low.insert(u, lu.min(lv));
                }
                if low[&v] == index[&v] {
                    let mut comp = Vec::new();
                    while let Some(w) = stack.pop() {
                        on.insert(w, false);
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    out.push(comp);
                }
            }
        }
    }
    out
}

fn depth(g: &Graph, mut i: usize) -> usize {
    let mut d = 0;
    while g.parent[i] != i {
        i = g.parent[i];
        d += 1;
    }
    d
}

/// Lasso to a fair cycle inside the not-goal region.
/// Weak fairness: for each actor in fair, if it is enabled in every state of
/// the cycle, some cycle edge must be taken by it.
fn liveness_violation(g: &Graph, goal: Live, fair: &[Actor]) -> Option<String> {
    let is_bad = |i: usize| !holds(&g.states[i], goal);
    let bad: Vec<usize> = (0..g.states.len()).filter(|&i| is_bad(i)).collect();
    let adj = |i: usize| -> Vec<usize> {
        g.edges[i]
            .iter()
            .map(|e| e.0)
            .filter(|&j| is_bad(j))
            .collect()
    };
    for comp in sccs(&bad, &adj) {
        let cyclic = comp.len() > 1 || g.edges[comp[0]].iter().any(|e| e.0 == comp[0]);
        if !cyclic {
            continue;
        }
        let in_comp = |j: usize| comp.contains(&j);
        let fair_ok = fair.iter().all(|&a| {
            let taken = comp
                .iter()
                .any(|&i| g.edges[i].iter().any(|e| e.1 == a && in_comp(e.0)));
            let always_enabled = comp.iter().all(|&i| g.edges[i].iter().any(|e| e.1 == a));
            taken || !always_enabled
        });
        if fair_ok {
            let target = *comp.iter().min_by_key(|&&i| depth(g, i)).unwrap();
            let mut t = trace(g, target);
            t.push_str(&format!(
                "  ... fair cycle of {} state(s) that never reaches the goal\n",
                comp.len()
            ));
            return Some(t);
        }
    }
    None
}

struct Report {
    states: usize,
    s1: Option<String>,
    s2: Option<String>,
    s3: Option<String>,
    s4: Option<String>,
    fa: Option<String>,
    fa_live: Option<String>,
    lb: Option<String>,
    ld: Option<String>,
    deadlock: Option<String>,
}

fn check(rules: Rules) -> Report {
    let g = explore(rules);
    let pool_and_builds = [Actor::Pool, Actor::Default, Actor::BLoad, Actor::Caller];
    let s3 =
        (0..MAX_RELOADS).find_map(|k| liveness_violation(&g, Live::Reload(k), &pool_and_builds));
    Report {
        states: g.states.len(),
        s1: safety_violation(&g, |s| s.p_loading() && s.b == B::Held),
        s2: safety_violation(&g, |s| s.p_running > 1),
        s3,
        s4: safety_violation(&g, |s| {
            s.read == Read::Snapshot && (s.p_done_mask & !1) == 0
        })
        .or_else(|| add_answered_under_gate(&g)),
        fa: safety_violation(&g, |s| {
            s.fadd_during_load && (s.fadd != FAdd::Loading || s.fadd_snap)
        })
        .map(|trace| {
            format!(
                "the add did not come back as INDEX_FOLDER_LOADING with no partial publish\n{trace}"
            )
        }),
        fa_live: liveness_violation(&g, Live::FirstAdd, &[Actor::Pool, Actor::Default]),
        lb: liveness_violation(&g, Live::BAnswered, &[Actor::BLoad, Actor::Pool]),
        ld: liveness_violation(&g, Live::PReady, &[Actor::Pool, Actor::Default]),
        deadlock: deadlock(&g),
    }
}

fn show(name: &str, v: &Option<String>) {
    match v {
        None => println!("{name}: holds"),
        Some(t) => println!("{name}: COUNTEREXAMPLE\n{t}"),
    }
}

fn props(r: &Report) -> Vec<(&'static str, bool)> {
    vec![
        ("S1", r.s1.is_some()),
        ("S2", r.s2.is_some()),
        ("S3", r.s3.is_some()),
        ("S4", r.s4.is_some()),
        ("FA", r.fa.is_some()),
        ("FA-live", r.fa_live.is_some()),
        ("LB", r.lb.is_some()),
        ("LD", r.ld.is_some()),
        ("DEADLOCK", r.deadlock.is_some()),
    ]
}

fn print_report(name: &str, r: &Report) {
    println!("{name} reachable states: {}", r.states);
    for (n, v) in [
        ("S1", &r.s1),
        ("S2", &r.s2),
        ("S3", &r.s3),
        ("S4", &r.s4),
        ("FA", &r.fa),
        ("FA-live", &r.fa_live),
        ("LB", &r.lb),
        ("LD", &r.ld),
        ("DEADLOCK", &r.deadlock),
    ] {
        show(n, v);
    }
}

/// Asserts that exactly the properties in expected have a counterexample.
fn assert_exactly(name: &str, r: &Report, expected: &[&str]) {
    print_report(name, r);
    let failed: Vec<&str> = props(r).into_iter().filter(|p| p.1).map(|p| p.0).collect();
    println!("{name} broken properties: {failed:?}, expected: {expected:?}");
    assert_eq!(failed, expected, "{name}");
}

#[test]
fn v1314_passes_all_properties_if_caller_retries() {
    assert_exactly("V1314", &check(Rules::V1314), &[]);
}

#[test]
fn v1313_breaks_s1_b_add_held_until_timeout() {
    let r = check(Rules::V1313);
    assert_exactly("V1313", &r, &["S1", "LB"]);
    assert!(r.s1.unwrap().contains("HELD"));
}

#[test]
fn caller_gives_up_breaks_s3_if_caller_retries() {
    assert_exactly("CallerGivesUp", &check(Rules::CallerGivesUp), &["S3"]);
}

#[test]
fn no_gate_no_reload_lock_breaks_s2_concurrent_builds() {
    assert_exactly("NoGateNoReload", &check(Rules::NoGateNoReload), &["S2"]);
}

#[test]
fn never_finish_batch_is_reported_as_deadlock() {
    let r = check(Rules::NeverFinishBatch);
    print_report("NeverFinishBatch", &r);
    assert!(r.deadlock.is_some(), "NeverFinishBatch must be a deadlock");
}

#[test]
fn no_join_breaks_fa_first_add_during_cold_load() {
    assert_exactly("NoJoin", &check(Rules::NoJoin), &["FA", "FA-live"]);
}

#[test]
fn block_until_commit_breaks_fa_add_answered_at_commit() {
    assert_exactly(
        "BlockUntilCommit",
        &check(Rules::BlockUntilCommit),
        &["FA", "FA-live"],
    );
}

#[test]
fn snapshot_while_gate_breaks_s4_answered_under_gate() {
    assert_exactly(
        "SnapshotWhileGate",
        &check(Rules::SnapshotWhileGate),
        &["S4"],
    );
}
