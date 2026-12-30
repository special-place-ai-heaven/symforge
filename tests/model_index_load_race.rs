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
//!   RULES     V1314 | V1313 | NoRetryQueued | NoGateNoReload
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
//!                     V1314: gate.try_write + loading/retry_queued/reload-lock
//!                     check; if P is building -> Busy, retry_queued := true.
//!                     NoRetryQueued: same, but retry_queued is never set.
//!                     NoGateNoReload / V1313: starts a second build of P.
//!     FirstAddP       add of P; joins an in-flight cold load of P and is
//!                     answered at its commit; after a Ready fresh load it
//!                     skips the reload and is answered from the snapshot.
//!     ReadP           targeted read of P (gate.try_read): Busy if the gate is
//!                     write-held, Busy if P has no complete snapshot yet,
//!                     else the last complete snapshot. Never blocks.
//!     RetryRunner     after a P build commits with retry_queued set, consumes
//!                     it once and starts exactly one follow-up build of P.
//!     Pool            1 worker; a batch of P or B runs only while it holds it.
//!
//!   STATE
//!     p_started, p_left, p_holds_pool, p_done, p_running (builds of P),
//!     p_starts, p_done_mask (completed builds by start number), retry_queued,
//!     gate_w (index_folder holds the gate for write during its inline build),
//!     reload_waiting (a reload blocked on BackgroundLoad.reload),
//!     b = {Idle, Held, TimedOut, Dispatched, Done}, b_left, b_holds_pool,
//!     fadd = {None, Joined, Answered}, read = {None, Snapshot, Busy},
//!     reloads[<=2] = start count of P at issue time.
//!
//!   PROPERTIES
//!     S1 safety   p loading /\ b = Held is never true (front never holds a
//!                 call aimed at another project while the default loads).
//!     S2 safety   p_running <= 1 (no two concurrent builds of one project).
//!     S3 liveness every reload of P issued at start count t is followed by a
//!                 completed build of P whose start number is > t.
//!                 Fairness: weak fairness on the pool, P builds, RetryRunner.
//!     S4 safety   a read of P never blocks and never returns partial data:
//!                 read in {None, Snapshot, Busy}; Snapshot only if P has a
//!                 committed snapshot.
//!     FA safety   a first add of P is never skipped unanswered: once P is
//!                 Ready, fadd = Joined is impossible.
//!     LB liveness b in {Dispatched, Held, TimedOut} ~> b = Done.
//!                 Fairness: weak fairness on B's load and the pool ONLY.
//!     LD liveness TRUE ~> P Ready. Fairness: pool + DefaultLoader.
//!     DEADLOCK    every non-terminal state has a successor (lock order:
//!                 gate RwLock -> BackgroundLoad.reload Mutex; reload never
//!                 waits for the gate because it uses try_write).
//!
//!   OUTCOMES  Answered-from-snapshot (Snapshot), Busy/Loading (Busy),
//!             COMMITTED (snapshot swap at last batch), Coalesced (retry_queued),
//!             TOO_LATE (TimedOut).

use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rules {
    V1314,
    V1313,
    NoRetryQueued,
    NoGateNoReload,
}

impl Rules {
    /// v13.1.4 gate + reload-lock protocol (also kept by NoRetryQueued).
    fn guarded(self) -> bool {
        matches!(self, Rules::V1314 | Rules::NoRetryQueued)
    }
    /// Batched pool sharing (indexing_batches) exists from v13.1.4 on.
    fn batched(self) -> bool {
        self != Rules::V1313
    }
    fn retry_queued(self) -> bool {
        matches!(self, Rules::V1314 | Rules::NoGateNoReload)
    }
}

const BATCHES: u8 = 2;
const MAX_RELOADS: usize = 2;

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Read {
    None,
    Snapshot,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Reload {
    issued: bool,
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
    retry_queued: bool,
    gate_w: bool,
    reload_waiting: bool,
    b: B,
    b_left: u8,
    b_holds_pool: bool,
    fadd: FAdd,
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
            retry_queued: false,
            gate_w: false,
            reload_waiting: false,
            b: B::Idle,
            b_left: 0,
            b_holds_pool: false,
            fadd: FAdd::None,
            read: Read::None,
            reloads: [Reload {
                issued: false,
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
    /// Stopped with work still owed: a build or load unfinished, a joined
    /// first add unanswered, a blocked reload, or P never Ready.
    fn stuck(&self) -> bool {
        self.p_building()
            || self.reload_waiting
            || !self.p_done
            || matches!(self.b, B::Dispatched)
            || self.fadd == FAdd::Joined
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actor {
    Default,
    Pool,
    BLoad,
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
    // A P batch ends.
    if s.p_holds_pool {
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
    // P becomes Ready once its cold load committed and no build of P runs.
    if s.p_started && !s.p_done && (s.p_done_mask & !1) != 0 && s.p_running == 0 {
        let mut n = *s;
        n.p_done = true;
        push(n, "DefaultLoader: P Ready", Actor::Default);
    }
    // RetryRunner: retry_queued consumed once after the build.
    if rules.retry_queued() && s.retry_queued && s.p_running == 0 && !s.reload_waiting {
        let mut n = *s;
        n.retry_queued = false;
        n.start_p_build();
        push(
            n,
            "RetryRunner: retry_queued consumed, follow-up build of P",
            Actor::Default,
        );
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
            at: s.p_starts,
        };
        if rules.guarded() {
            let busy = s.gate_w || s.retry_queued || s.p_building();
            if busy {
                if rules.retry_queued() && s.p_building() {
                    n.retry_queued = true;
                    push(n, "ReloadP: P building, Busy, retry_queued set", Actor::Env);
                } else {
                    push(n, "ReloadP: P busy, Busy (not remembered)", Actor::Env);
                }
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

    // FirstAddP.
    if s.fadd == FAdd::None && s.p_started {
        let mut n = *s;
        if s.p_building() && !s.p_done {
            n.fadd = FAdd::Joined;
            push(n, "FirstAddP: joins in-flight cold load of P", Actor::Env);
        } else if s.p_done {
            n.fadd = FAdd::Answered;
            push(
                n,
                "FirstAddP: P Ready fresh, skip reload, answered",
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
    out
}

struct Graph {
    states: Vec<State>,
    labels: Vec<&'static str>,
    parent: Vec<usize>,
    edges: Vec<Vec<(usize, Actor)>>,
}

fn explore(rules: Rules) -> Graph {
    let mut g = Graph {
        states: vec![State::init()],
        labels: vec!["init"],
        parent: vec![0],
        edges: vec![Vec::new()],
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
                    queue.push_back(j);
                    j
                }
            };
            g.edges[i].push((j, actor));
        }
        if g.edges[i].is_empty() {
            // A finished state stutters, so liveness sees it as a cycle.
            g.edges[i].push((i, Actor::Env));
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
            "  {k}: {} | P started={} left={} running={} done={} retry={} gate_w={} | B {:?} | fadd {:?} read {:?}\n",
            g.labels[i],
            s.p_started,
            s.p_left,
            s.p_running,
            s.p_done,
            s.retry_queued,
            s.gate_w,
            s.b,
            s.fadd,
            s.read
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
        .position(|(i, s)| g.edges[i].is_empty() && s.stuck())
        .map(|i| trace(g, i))
}

#[derive(Clone, Copy)]
enum Live {
    Reload(usize),
    BAnswered,
    PReady,
}

fn holds(s: &State, p: Live) -> bool {
    match p {
        Live::Reload(k) => !s.reloads[k].issued || s.reload_satisfied(&s.reloads[k]),
        Live::BAnswered => s.b == B::Idle || s.b == B::Done,
        Live::PReady => s.p_done,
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
    lb: Option<String>,
    ld: Option<String>,
    deadlock: Option<String>,
}

fn check(rules: Rules) -> Report {
    let g = explore(rules);
    let pool_and_builds = [Actor::Pool, Actor::Default, Actor::BLoad];
    let s3 =
        (0..MAX_RELOADS).find_map(|k| liveness_violation(&g, Live::Reload(k), &pool_and_builds));
    Report {
        states: g.states.len(),
        s1: safety_violation(&g, |s| s.p_loading() && s.b == B::Held),
        s2: safety_violation(&g, |s| s.p_running > 1),
        s3,
        s4: safety_violation(&g, |s| {
            s.read == Read::Snapshot && (s.p_done_mask & !1) == 0
        }),
        fa: safety_violation(&g, |s| s.fadd == FAdd::Joined && !s.p_building()),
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

#[test]
fn v1314_passes_all_properties() {
    let r = check(Rules::V1314);
    println!("V1314 reachable states: {}", r.states);
    show("S1", &r.s1);
    show("S2", &r.s2);
    show("S3", &r.s3);
    show("S4", &r.s4);
    show("FA", &r.fa);
    show("LB", &r.lb);
    show("LD", &r.ld);
    show("DEADLOCK", &r.deadlock);
    assert!(r.s1.is_none(), "S1");
    assert!(r.s2.is_none(), "S2");
    assert!(r.s3.is_none(), "S3");
    assert!(r.s4.is_none(), "S4");
    assert!(r.fa.is_none(), "first-add");
    assert!(r.lb.is_none(), "B-add liveness");
    assert!(r.ld.is_none(), "default Ready liveness");
    assert!(r.deadlock.is_none(), "deadlock");
}

#[test]
fn v1313_breaks_s1_b_add_held_until_timeout() {
    let r = check(Rules::V1313);
    println!("V1313 reachable states: {}", r.states);
    show("S1", &r.s1);
    let t = r.s1.expect("V1313 must yield an S1 counterexample");
    assert!(t.contains("HELD"), "{t}");
}

#[test]
fn no_retry_queued_breaks_s3_lost_reload() {
    let r = check(Rules::NoRetryQueued);
    println!("NoRetryQueued reachable states: {}", r.states);
    show("S3", &r.s3);
    assert!(
        r.s3.is_some(),
        "NoRetryQueued must yield an S3 counterexample"
    );
}

#[test]
fn no_gate_no_reload_lock_breaks_s2_concurrent_builds() {
    let r = check(Rules::NoGateNoReload);
    println!("NoGateNoReload reachable states: {}", r.states);
    show("S2", &r.s2);
    assert!(
        r.s2.is_some(),
        "NoGateNoReload must yield an S2 counterexample"
    );
}
