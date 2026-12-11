//! Mac ([`super::BARRIERS`], `emit::Options::halves_coalesce`,
//! `MACBOX_HALVES_COALESCE=1`): consecutive hand-overs across the halves of
//! a console wave at one group barrier instead of one each.
//!
//! In halves every hand-over (`lower::exchange`: a half's ballot, a lane's
//! value, a lockstep branch's condition) is "store own slot, barrier, load
//! the other half's slot". Two of them in a row in one block are
//!
//! ```text
//! store A; B1; loads of A; <arithmetic>; store B; B2; loads of B
//! ```
//!
//! and where store B (its address and value) is made of nothing B1 orders
//! (no load after B1, no memory read at all), it can be made before B1:
//!
//! ```text
//! store A; <what store B is made of>; store B; B1; loads of A; <rest>; loads of B
//! ```
//!
//! B2 is then left out. A chain of hand-overs whose stores read none of the
//! chain's loads meets at one barrier.
//!
//! Why the module does the same, for every thread of the group (both
//! barriers are full group barriers with the same mode: every thread
//! syncs, group-shared memory fenced):
//!
//! 1. A moved store `S` of global `G` was after B1 and is now before it. A
//!    thread's access to `G` that B1 ordered before `S` (one between the
//!    barrier before B1, on any path, and B1) would now race with it: there
//!    must be none (the forward facts: what was touched since the last
//!    barrier, at B1). A load of `G` between B1 and `S` by the same thread
//!    would now see `S`: there must be none (no load of a moved store's
//!    global in the window). What came after B2 is ordered after `S` by B1
//!    as it was by B2.
//! 2. With B2 gone, what stays between B1 and B2 (loads of group-shared
//!    memory, arithmetic, wave operations) is no longer ordered before what
//!    follows B2 up to the next barrier. Only a store there to a global
//!    loaded in the window could tell (the backward facts: what is stored
//!    before the next barrier, after B2): there must be none.
//! 3. Moving arithmetic and wave operations within one block changes
//!    neither their values nor which lanes run them (every lane that runs
//!    the block runs both places). Anything else in the window (a memory
//!    read or write of the title, an atomic, another call with an effect,
//!    group-shared memory other than the hand-overs' own) leaves the pair
//!    as it is.
//!
//! Fewer barriers never add a wait, so no thread can hang where it did
//! not. Everything else in the module stays as it is.

use super::super::{Const, Module, Op, V, successors};
use super::Effect;

/// Barrier mode bits a merged pair must both have: every thread of the
/// group syncs, and group-shared memory is fenced.
const SYNC_AND_SHARED: i64 = 1 | 8;

/// A set of globals, or every global.
#[derive(Clone, PartialEq, Eq, Default)]
struct Set {
    all: bool,
    words: Vec<u64>,
}

impl Set {
    fn insert(&mut self, g: u32) {
        let (w, b) = ((g / 64) as usize, g % 64);
        if self.words.len() <= w {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1 << b;
    }

    fn has(&self, g: u32) -> bool {
        self.all || self.words.get((g / 64) as usize).is_some_and(|w| w >> (g % 64) & 1 != 0)
    }

    fn clear(&mut self) {
        self.all = false;
        self.words.clear();
    }

    fn union(&mut self, other: &Set) {
        self.all |= other.all;
        if self.words.len() < other.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a |= b;
        }
    }
}

/// What an instruction is, for the pass.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// No effect, a value of its operands alone (arithmetic, a constant
    /// table's read, a pure call).
    Pure,
    /// A wave operation: a value of its operands and of the lanes that run
    /// it.
    Lanes,
    /// A barrier, with its mode where it is a constant.
    Barrier(Option<i64>),
    /// A load of group-shared global `g`; `true` for a hand-over's own.
    Load(u32, bool),
    /// A store to group-shared global `g`; `true` for a hand-over's own.
    Store(u32, bool),
    /// An atomic on group-shared global `g`.
    Atomic(u32),
    /// Group-shared memory through a pointer of unknown root, or memory of
    /// unknown kind.
    Unknown,
    /// Anything else with an effect or a memory read (title memory,
    /// textures, outputs).
    Other,
}

impl Kind {
    /// The group-shared globals it reads or writes, for the forward facts.
    fn touches(self, set: &mut Set) {
        match self {
            Kind::Load(g, _) | Kind::Store(g, _) | Kind::Atomic(g) => set.insert(g),
            Kind::Unknown => set.all = true,
            _ => {}
        }
    }

    /// The group-shared globals it writes, for the backward facts.
    fn writes(self, set: &mut Set) {
        match self {
            Kind::Store(g, _) | Kind::Atomic(g) => set.insert(g),
            Kind::Unknown => set.all = true,
            _ => {}
        }
    }

    /// Whether it ends what a barrier orders: a full group barrier.
    fn resets(self) -> bool {
        matches!(self, Kind::Barrier(Some(m)) if m & SYNC_AND_SHARED == SYNC_AND_SHARED)
    }
}

/// Whether global `name` is a hand-over's slots (`lower::exchange`).
fn handover(name: &str) -> bool {
    name.starts_with("exchange") || name.starts_with("lockstep")
}

struct Pass<'m> {
    m: &'m mut Module,
    effects: Vec<Effect>,
    reached: Vec<bool>,
    preds: Vec<Vec<usize>>,
    kinds: Vec<Kind>,
}

impl Pass<'_> {
    /// The global `p` points into, through element addresses and casts.
    fn root(&self, mut p: V) -> Option<u32> {
        loop {
            match p {
                V::Global(g) => return Some(g),
                V::Inst(i) => match &self.m.insts[i as usize].op {
                    Op::Gep(_, base, _) => p = *base,
                    Op::Cast(_, x) => p = *x,
                    _ => return None,
                },
                _ => return None,
            }
        }
    }

    fn memory(&self, p: V, shared: impl Fn(u32, bool) -> Kind) -> Kind {
        match self.root(p) {
            Some(g) => {
                let global = &self.m.globals[g as usize];
                if global.space == 3 {
                    shared(g, handover(&global.name))
                } else if global.init.is_some() {
                    // A constant table: never written.
                    Kind::Pure
                } else {
                    Kind::Unknown
                }
            }
            None => Kind::Unknown,
        }
    }

    fn kind(&self, i: u32) -> Kind {
        match &self.m.insts[i as usize].op {
            Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) => {
                Kind::Pure
            }
            Op::Gep(..) => Kind::Pure,
            Op::Phi(_) => Kind::Pure,
            Op::Load(p) => self.memory(*p, Kind::Load),
            Op::Store(p, _) => self.memory(*p, Kind::Store),
            Op::AtomicRmw(_, p, _) | Op::CmpXchg(p, ..) => {
                match self.memory(*p, |g, _| Kind::Atomic(g)) {
                    Kind::Pure => Kind::Unknown,
                    k => k,
                }
            }
            Op::Call(f, args) => {
                let func = &self.m.funcs[*f as usize];
                if func.name == "dx.op.barrier" {
                    let mode = args.get(1).and_then(|&a| match a {
                        V::Const(c) => match self.m.consts[c as usize].1 {
                            Const::Int(v) => Some(v),
                            _ => None,
                        },
                        _ => None,
                    });
                    return Kind::Barrier(mode);
                }
                match self.effects[*f as usize] {
                    Effect::Pure => Kind::Pure,
                    Effect::Lanes => Kind::Lanes,
                    Effect::Reads | Effect::Writes => Kind::Other,
                }
            }
        }
    }

    /// Per reached block: the globals touched since the last full barrier
    /// on some path, at its start (forward), and those stored before the
    /// next full barrier on some path, at its end (backward).
    fn facts(&self) -> (Vec<Set>, Vec<Set>) {
        let n = self.m.blocks.len();
        let mut fwd_in = vec![Set::default(); n];
        let mut bwd_out = vec![Set::default(); n];
        // Each block's own effect: whether it holds a full barrier, and
        // what it touches after its last one (forward) or stores before
        // its first one (backward).
        let mut gen_f = vec![Set::default(); n];
        let mut gen_b = vec![Set::default(); n];
        let mut cuts = vec![false; n];
        for b in 0..n {
            if !self.reached[b] {
                continue;
            }
            let body = &self.m.blocks[b].body;
            for &i in body {
                let k = self.kinds[i as usize];
                if k.resets() {
                    cuts[b] = true;
                    gen_f[b].clear();
                } else {
                    k.touches(&mut gen_f[b]);
                }
            }
            for &i in body {
                let k = self.kinds[i as usize];
                if k.resets() {
                    break;
                }
                k.writes(&mut gen_b[b]);
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for b in 0..n {
                if !self.reached[b] {
                    continue;
                }
                let mut fin = Set::default();
                for &p in &self.preds[b] {
                    let mut out = gen_f[p].clone();
                    if !cuts[p] {
                        out.union(&fwd_in[p]);
                    }
                    fin.union(&out);
                }
                if fin != fwd_in[b] {
                    fwd_in[b] = fin;
                    changed = true;
                }
                let mut bout = Set::default();
                for &s in successors(self.m.blocks[b].term).iter() {
                    let mut inn = gen_b[s].clone();
                    if !cuts[s] {
                        inn.union(&bwd_out[s]);
                    }
                    bout.union(&inn);
                }
                if bout != bwd_out[b] {
                    bwd_out[b] = bout;
                    changed = true;
                }
            }
        }
        (fwd_in, bwd_out)
    }

    /// Tries to merge the full barrier at body position `i1` of block `b`
    /// with the next barrier of the block, at `i2`. Returns whether it did.
    fn merge(&mut self, b: usize, i1: usize, i2: usize, fwd_in: &Set, bwd_out: &Set) -> bool {
        let body = self.m.blocks[b].body.clone();
        let (k1, k2) = (self.kinds[body[i1] as usize], self.kinds[body[i2] as usize]);
        if k1 != k2 || !k1.resets() {
            return false;
        }
        let window = &body[i1 + 1..i2];
        // What the window's stores are made of, within the window.
        let mut moved = vec![false; window.len()];
        let at: std::collections::HashMap<u32, usize> =
            window.iter().enumerate().map(|(k, &i)| (i, k)).collect();
        let mut loaded = Set::default();
        for (k, &i) in window.iter().enumerate().rev() {
            match self.kinds[i as usize] {
                Kind::Store(_, true) => moved[k] = true,
                Kind::Load(g, true) => loaded.insert(g),
                Kind::Pure | Kind::Lanes => {}
                _ => return false,
            }
        }
        // Operands of what moves move with it (walked from the last).
        for k in (0..window.len()).rev() {
            if !moved[k] {
                continue;
            }
            let mut bad = false;
            super::super::for_each_operand(&self.m.insts[window[k] as usize].op, |v| {
                if let V::Inst(j) = v
                    && let Some(&d) = at.get(&j)
                {
                    match self.kinds[j as usize] {
                        Kind::Pure | Kind::Lanes => moved[d] = true,
                        _ => bad = true,
                    }
                }
            });
            if bad {
                return false;
            }
        }
        // 1: nothing B1 orders before a moved store touches its global,
        // and the window does not load it.
        let mut before = fwd_in.clone();
        for &i in &body[..i1] {
            let k = self.kinds[i as usize];
            if k.resets() {
                before.clear();
            } else {
                k.touches(&mut before);
            }
        }
        for &i in window {
            if let Kind::Store(g, _) = self.kinds[i as usize]
                && (before.has(g) || loaded.has(g))
            {
                return false;
            }
        }
        // 2: nothing after B2, up to the next barrier, stores to a global
        // the window loads.
        let mut after = Set::default();
        let mut cut = false;
        for &i in &body[i2 + 1..] {
            let k = self.kinds[i as usize];
            if k.resets() {
                cut = true;
                break;
            }
            k.writes(&mut after);
        }
        if !cut {
            after.union(bwd_out);
        }
        for &i in window {
            if let Kind::Load(g, _) = self.kinds[i as usize]
                && after.has(g)
            {
                return false;
            }
        }
        // The new order: what moves, B1, what stays, and on without B2.
        let mut out = Vec::with_capacity(body.len() - 1);
        out.extend_from_slice(&body[..i1]);
        out.extend(window.iter().zip(&moved).filter(|(_, m)| **m).map(|(i, _)| *i));
        out.push(body[i1]);
        out.extend(window.iter().zip(&moved).filter(|(_, m)| !**m).map(|(i, _)| *i));
        out.extend_from_slice(&body[i2 + 1..]);
        self.m.blocks[b].body = out;
        true
    }
}

impl Module {
    /// [`super::BARRIERS`]: merges consecutive group barriers of a block
    /// where only hand-overs and arithmetic stand between them (the module
    /// notes). Returns how many barriers the reached blocks held, and how
    /// many it left out.
    pub(crate) fn coalesce_barriers(&mut self) -> (usize, usize) {
        if self.blocks.is_empty() {
            return (0, 0);
        }
        let Some(barrier) = self.funcs.iter().position(|f| f.name == "dx.op.barrier") else {
            return (0, 0);
        };
        let reached = self.reached();
        let seen = (self.blocks.iter().zip(&reached))
            .filter(|(_, r)| **r)
            .flat_map(|(blk, _)| &blk.body)
            .filter(|&&i| {
                matches!(&self.insts[i as usize].op, Op::Call(f, _) if *f as usize == barrier)
            })
            .count();
        if seen < 2 {
            return (seen, 0);
        }
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if reached[b] {
                for &s in successors(blk.term).iter() {
                    preds[s].push(b);
                }
            }
        }
        let effects = self.effects();
        let mut pass = Pass {
            m: self,
            effects,
            reached,
            preds,
            kinds: Vec::new(),
        };
        pass.kinds = (0..pass.m.insts.len() as u32).map(|i| pass.kind(i)).collect();
        let mut removed = 0;
        let (mut fwd_in, mut bwd_out) = pass.facts();
        for b in 0..pass.m.blocks.len() {
            if !pass.reached[b] {
                continue;
            }
            let mut from = 0;
            loop {
                let body = &pass.m.blocks[b].body;
                let barriers: Vec<usize> = (from..body.len())
                    .filter(|&k| matches!(pass.kinds[body[k] as usize], Kind::Barrier(_)))
                    .take(2)
                    .collect();
                let [i1, i2] = barriers[..] else { break };
                let b1 = body[i1];
                if pass.merge(b, i1, i2, &fwd_in[b], &bwd_out[b]) {
                    removed += 1;
                    (fwd_in, bwd_out) = pass.facts();
                    // B1 moved down by what moved before it; it meets the
                    // next barrier from where it is now.
                    from = (pass.m.blocks[b].body.iter())
                        .position(|&i| i == b1)
                        .expect("the first barrier stays");
                } else {
                    from = i2;
                }
            }
        }
        (seen, removed)
    }
}

#[cfg(test)]
mod tests {
    //! The pass on small modules, each run by a model of a thread group:
    //! every order of the threads' steps is tried, and the pass must leave
    //! the set of results (each thread's outputs, or a hang) as it was. The
    //! model is checked to see a race where a barrier is missing.

    use super::super::super::{Attr, Bin, Term, Ty, pred};
    use super::*;
    use std::collections::{BTreeMap, BTreeSet, HashSet};

    /// Threads of the modelled group (each a host wave of one lane).
    const THREADS: u32 = 2;
    /// A full group barrier's mode (`Lower::tgsm_barrier`).
    const FULL: u32 = 1 | 8;

    struct Kit {
        m: Module,
        i32t: Ty,
        tid: V,
        ballot: V,
        barrier: V,
        read: V,
        out: V,
        op: V,
    }

    fn kit() -> Kit {
        let mut m = Module::default();
        let i32t = m.int(32);
        let void = m.void();
        let unary = m.func_ty(i32t, vec![i32t, i32t]);
        let binary = m.func_ty(void, vec![i32t, i32t, i32t]);
        let bar = m.func_ty(void, vec![i32t, i32t]);
        for t in [unary, binary, bar] {
            m.ptr(t);
        }
        let tid = m.function("dx.op.threadIdInGroup.i32", unary, Some(Attr::ReadNone), false);
        let ballot = m.function("dx.op.waveActiveBallot.i32", unary, Some(Attr::NoUnwind), false);
        let read = m.function("dx.op.bufferLoad.i32", unary, Some(Attr::ReadOnly), false);
        let out = m.function("dx.op.bufferStore.i32", binary, Some(Attr::NoUnwind), false);
        let barrier = m.function("dx.op.barrier", bar, Some(Attr::NoDuplicate), false);
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let op = m.i32(0);
        Kit {
            m,
            i32t,
            tid,
            ballot,
            barrier,
            read,
            out,
            op,
        }
    }

    impl Kit {
        fn slots(&mut self, name: &str) -> V {
            let arr = self.m.array(THREADS, self.i32t);
            self.m.global(name, arr, 3)
        }

        fn tid(&mut self, b: usize) -> V {
            let zero = self.m.i32(0);
            self.m.call(b, self.tid, vec![self.op, zero])
        }

        fn barrier(&mut self, b: usize, mode: u32) {
            let mode = self.m.i32(mode);
            self.m.call(b, self.barrier, vec![self.op, mode]);
        }

        /// A hand-over (`lower::exchange`): own slot, barrier, the other
        /// thread's slot.
        fn hand(&mut self, b: usize, slots: V, x: V) -> V {
            let t = self.tid(b);
            let own = self.m.element(b, slots, t);
            self.m.store(b, own, x);
            self.barrier(b, FULL);
            let one = self.m.i32(1);
            let other = self.m.bin(b, Bin::Xor, t, one);
            let at = self.m.element(b, slots, other);
            self.m.load(b, at)
        }

        /// A wave's ballot of `x != 0` (one lane: its bit).
        fn ballot(&mut self, b: usize, x: V) -> V {
            self.m.call(b, self.ballot, vec![self.op, x])
        }

        fn out(&mut self, b: usize, x: V, y: V) {
            self.m.call(b, self.out, vec![self.op, x, y]);
        }

        fn read(&mut self, b: usize, x: V) -> V {
            self.m.call(b, self.read, vec![self.op, x])
        }

        /// `tid * k + c`.
        fn value(&mut self, b: usize, k: u32, c: u32) -> V {
            let t = self.tid(b);
            let (k, c) = (self.m.i32(k), self.m.i32(c));
            let x = self.m.bin(b, Bin::Mul, t, k);
            self.m.bin(b, Bin::Add, x, c)
        }
    }

    fn barriers(m: &Module) -> usize {
        let reached = m.reached();
        (m.blocks.iter().zip(&reached))
            .filter(|(_, r)| **r)
            .flat_map(|(blk, _)| &blk.body)
            .filter(|&&i| {
                matches!(&m.insts[i as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier")
            })
            .count()
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
    enum Val {
        Int(u32),
        Ptr(u32, u32),
    }

    #[derive(Clone, PartialEq, Eq, Hash, Debug)]
    struct Thread {
        block: usize,
        pos: usize,
        vals: BTreeMap<u32, Val>,
        waiting: bool,
        done: bool,
        outs: Vec<(u32, u32)>,
    }

    #[derive(Clone, PartialEq, Eq, Hash)]
    struct Group {
        threads: Vec<Thread>,
        mem: BTreeMap<(u32, u32), u32>,
    }

    /// What a run can end with: each thread's outputs in order, or `None`
    /// for a group that hangs at a barrier.
    type Outcome = Option<Vec<Vec<(u32, u32)>>>;

    fn int(m: &Module, t: &Thread, v: V) -> u32 {
        match val(m, t, v) {
            Val::Int(x) => x,
            Val::Ptr(..) => panic!("a pointer as a number"),
        }
    }

    fn val(m: &Module, t: &Thread, v: V) -> Val {
        match v {
            V::Const(c) => match m.consts[c as usize].1 {
                Const::Int(x) => Val::Int(x as u32),
                _ => Val::Int(0),
            },
            V::Global(g) => Val::Ptr(g, 0),
            V::Inst(i) => t.vals[&i],
            V::Func(_) => panic!("a function as a value"),
        }
    }

    /// Enters block `to` from `from`: its joins take their values for the
    /// edge, all at once.
    fn enter(m: &Module, t: &mut Thread, from: usize, to: usize) {
        let joins: Vec<(u32, Val)> = (m.blocks[to].phis.iter())
            .map(|&p| {
                let Op::Phi(inc) = &m.insts[p as usize].op else { unreachable!() };
                let (v, _) = inc.iter().find(|(_, b)| *b == from).expect("an incoming value");
                (p, val(m, t, *v))
            })
            .collect();
        t.vals.extend(joins);
        (t.block, t.pos) = (to, 0);
    }

    /// One step of thread `k`; `false` where it cannot step (waiting, done).
    fn step(m: &Module, g: &mut Group, k: usize) -> bool {
        let tid = k as u32;
        let Group { threads, mem } = g;
        let t = &mut threads[k];
        if t.done || t.waiting {
            return false;
        }
        let body = &m.blocks[t.block].body;
        let Some(&i) = body.get(t.pos) else {
            match m.blocks[t.block].term.expect("terminated") {
                Term::Ret => t.done = true,
                Term::Br(to) => {
                    let from = t.block;
                    enter(m, t, from, to);
                }
                Term::CondBr(c, a, b) => {
                    let from = t.block;
                    let to = if int(m, t, c) != 0 { a } else { b };
                    enter(m, t, from, to);
                }
            }
            return true;
        };
        let r = match &m.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                let (a, b) = (int(m, t, *a), int(m, t, *b));
                Val::Int(match op {
                    Bin::Add => a.wrapping_add(b),
                    Bin::Sub => a.wrapping_sub(b),
                    Bin::Mul => a.wrapping_mul(b),
                    Bin::And => a & b,
                    Bin::Or => a | b,
                    Bin::Xor => a ^ b,
                    other => panic!("{other:?}"),
                })
            }
            Op::Cmp(p, a, b) => {
                let (a, b) = (int(m, t, *a), int(m, t, *b));
                Val::Int(u32::from(match *p {
                    pred::EQ => a == b,
                    pred::NE => a != b,
                    pred::IULT => a < b,
                    other => panic!("{other}"),
                }))
            }
            Op::Select(c, a, b) => {
                if int(m, t, *c) != 0 {
                    val(m, t, *a)
                } else {
                    val(m, t, *b)
                }
            }
            Op::Gep(_, base, idx) => {
                let Val::Ptr(g, _) = val(m, t, *base) else { panic!() };
                Val::Ptr(g, int(m, t, idx[1]))
            }
            Op::Load(p) => {
                let Val::Ptr(g, x) = val(m, t, *p) else { panic!() };
                // Memory nothing has stored to holds a stale value.
                Val::Int(*mem.get(&(g, x)).unwrap_or(&0xDEAD))
            }
            Op::Store(p, v) => {
                let Val::Ptr(g, x) = val(m, t, *p) else { panic!() };
                let v = int(m, t, *v);
                mem.insert((g, x), v);
                Val::Int(0)
            }
            Op::Call(f, args) => {
                let name = m.funcs[*f as usize].name.as_str();
                match name {
                    "dx.op.barrier" => {
                        t.waiting = true;
                        return true;
                    }
                    "dx.op.threadIdInGroup.i32" => Val::Int(tid),
                    "dx.op.waveActiveBallot.i32" => Val::Int(u32::from(int(m, t, args[1]) != 0)),
                    "dx.op.bufferLoad.i32" => {
                        Val::Int(int(m, t, args[1]).wrapping_mul(2_654_435_761) ^ 0x1234)
                    }
                    "dx.op.bufferStore.i32" => {
                        let o = (int(m, t, args[1]), int(m, t, args[2]));
                        t.outs.push(o);
                        Val::Int(0)
                    }
                    other => panic!("{other}"),
                }
            }
            other => panic!("{other:?}"),
        };
        t.vals.insert(i, r);
        t.pos += 1;
        true
    }

    /// Every result module `m` can end with, over every order of its
    /// threads' steps.
    fn outcomes(m: &Module) -> BTreeSet<Outcome> {
        let start = Thread {
            block: 0,
            pos: 0,
            vals: BTreeMap::new(),
            waiting: false,
            done: false,
            outs: Vec::new(),
        };
        let start = Group {
            threads: vec![start; THREADS as usize],
            mem: BTreeMap::new(),
        };
        let mut seen = HashSet::new();
        let mut stack = vec![start];
        let mut ends = BTreeSet::new();
        while let Some(g) = stack.pop() {
            if !seen.insert(g.clone()) {
                continue;
            }
            assert!(seen.len() < 2_000_000, "too many states");
            if g.threads.iter().all(|t| t.done) {
                ends.insert(Some(g.threads.iter().map(|t| t.outs.clone()).collect()));
                continue;
            }
            let live = g.threads.iter().filter(|t| !t.done);
            if live.clone().all(|t| t.waiting) {
                if g.threads.iter().any(|t| t.done) {
                    ends.insert(None);
                    continue;
                }
                let mut n = g;
                for t in &mut n.threads {
                    t.waiting = false;
                    t.pos += 1;
                }
                stack.push(n);
                continue;
            }
            for k in 0..THREADS as usize {
                let mut n = g.clone();
                if step(m, &mut n, k) {
                    stack.push(n);
                }
            }
        }
        ends
    }

    /// Runs the pass on `m` and checks that every result it can end with is
    /// one it could end with before, and back; returns the barriers left out.
    fn coalesced(mut m: Module) -> (usize, Module) {
        let before = outcomes(&m);
        assert!(!before.contains(&None), "the test program hangs");
        assert_eq!(before.len(), 1, "the test program races: {before:?}");
        let n = barriers(&m);
        let (seen, removed) = m.coalesce_barriers();
        assert_eq!(seen, n);
        assert_eq!(barriers(&m), n - removed);
        let after = outcomes(&m);
        assert_eq!(after, before, "the pass changed what the group can end with");
        let _ = m.write();
        (removed, m)
    }

    /// Two hand-overs whose second store reads nothing of the first's loads
    /// (a ballot and a value, as `Lower::exchanged_first` makes) meet at one
    /// barrier; the second store now comes before it.
    #[test]
    fn two_independent_handovers_meet_at_one_barrier() {
        let mut k = kit();
        let b = k.m.new_block();
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        let x = k.value(b, 3, 10);
        let bx = k.ballot(b, x);
        let got_a = k.hand(b, a, bx);
        let y = k.value(b, 5, 20);
        let got_b = k.hand(b, s, y);
        k.out(b, got_a, got_b);
        k.m.terminate(b, Term::Ret);
        let (removed, m) = coalesced(k.m);
        assert_eq!(removed, 1);
        // Both stores before the one barrier.
        let body = &m.blocks[b].body;
        let first_barrier = body
            .iter()
            .position(|&i| matches!(&m.insts[i as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier"))
            .unwrap();
        let stores = body.iter().filter(|&&i| matches!(m.insts[i as usize].op, Op::Store(..)));
        for &s in stores {
            assert!(body.iter().position(|&i| i == s).unwrap() < first_barrier);
        }
    }

    /// A chain of three meets at one.
    #[test]
    fn a_chain_of_three_meets_at_one_barrier() {
        let mut k = kit();
        let b = k.m.new_block();
        let slots: Vec<V> = (0..3).map(|n| k.slots(&format!("exchange{n}"))).collect();
        let mut got = Vec::new();
        for (n, &s) in (0u32..).zip(&slots) {
            let x = k.value(b, n + 2, 7 * n);
            got.push(k.hand(b, s, x));
        }
        let sum = k.m.bin(b, Bin::Add, got[0], got[1]);
        k.out(b, sum, got[2]);
        k.m.terminate(b, Term::Ret);
        assert_eq!(coalesced(k.m).0, 2);
    }

    /// The second store reads the first hand-over's result: it cannot go
    /// before the barrier that hands that over.
    #[test]
    fn a_store_made_of_a_handed_over_value_stays() {
        let mut k = kit();
        let b = k.m.new_block();
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        let x = k.value(b, 3, 10);
        let got_a = k.hand(b, a, x);
        let one = k.m.i32(1);
        let y = k.m.bin(b, Bin::Add, got_a, one);
        let got_b = k.hand(b, s, y);
        k.out(b, got_a, got_b);
        k.m.terminate(b, Term::Ret);
        assert_eq!(coalesced(k.m).0, 0);
    }

    /// A read or a write of memory between two hand-overs keeps both
    /// barriers, whether the store reads it or not.
    #[test]
    fn memory_between_keeps_both_barriers() {
        for write in [false, true] {
            for feeds in [false, true] {
                let mut k = kit();
                let b = k.m.new_block();
                let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
                let x = k.value(b, 3, 10);
                let got_a = k.hand(b, a, x);
                let t = k.tid(b);
                let r = if write {
                    k.out(b, t, t);
                    t
                } else {
                    k.read(b, t)
                };
                let y = if feeds { r } else { k.value(b, 5, 1) };
                let got_b = k.hand(b, s, y);
                k.out(b, got_a, got_b);
                k.m.terminate(b, Term::Ret);
                assert_eq!(coalesced(k.m).0, 0, "write {write}, feeds {feeds}");
            }
        }
    }

    /// The program's own LDS between two hand-overs keeps both barriers.
    #[test]
    fn program_lds_between_keeps_both_barriers() {
        let mut k = kit();
        let b = k.m.new_block();
        let (a, s, lds) = (k.slots("exchange0"), k.slots("exchange1"), k.slots("lds"));
        let x = k.value(b, 3, 10);
        let got_a = k.hand(b, a, x);
        let t = k.tid(b);
        let own = k.m.element(b, lds, t);
        k.m.store(b, own, got_a);
        let y = k.value(b, 5, 1);
        let got_b = k.hand(b, s, y);
        k.out(b, got_a, got_b);
        k.m.terminate(b, Term::Ret);
        assert_eq!(coalesced(k.m).0, 0);
    }

    /// One reused set of slots with a barrier after each hand-over's loads
    /// (the looped lockstep branch, `Lower::lockstep_stay`): the next store
    /// may not cross the barrier after the loads, nor that barrier go while
    /// a store follows; only the last one, with nothing stored after it,
    /// goes.
    #[test]
    fn a_reused_set_keeps_the_barriers_that_order_it() {
        let mut k = kit();
        let b = k.m.new_block();
        let l = k.slots("lockstep");
        let x = k.value(b, 3, 10);
        let got_a = k.hand(b, l, x);
        k.barrier(b, FULL);
        let y = k.value(b, 5, 20);
        let got_b = k.hand(b, l, y);
        k.barrier(b, FULL);
        k.out(b, got_a, got_b);
        k.m.terminate(b, Term::Ret);
        assert_eq!(coalesced(k.m).0, 1);
    }

    /// Hand-overs in two blocks stay as they are (the pass works within a
    /// block), and so do barriers of different modes.
    #[test]
    fn other_blocks_and_modes_stay() {
        let mut k = kit();
        let (b0, b1) = (k.m.new_block(), k.m.new_block());
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        let x = k.value(b0, 3, 10);
        let got_a = k.hand(b0, a, x);
        k.m.terminate(b0, Term::Br(b1));
        let y = k.value(b1, 5, 20);
        let got_b = k.hand(b1, s, y);
        k.out(b1, got_a, got_b);
        k.m.terminate(b1, Term::Ret);
        assert_eq!(coalesced(k.m).0, 0);

        let mut k = kit();
        let b = k.m.new_block();
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        let x = k.value(b, 3, 10);
        let got_a = k.hand(b, a, x);
        let y = k.value(b, 5, 20);
        let t = k.tid(b);
        let own = k.m.element(b, s, t);
        k.m.store(b, own, y);
        k.barrier(b, FULL | 2);
        let one = k.m.i32(1);
        let other = k.m.bin(b, Bin::Xor, t, one);
        let at = k.m.element(b, s, other);
        let got_b = k.m.load(b, at);
        k.out(b, got_a, got_b);
        k.m.terminate(b, Term::Ret);
        assert_eq!(coalesced(k.m).0, 0);
    }

    /// What a block before touched reaches a barrier through a block with
    /// no barrier of its own: the slots loaded two blocks up are not stored
    /// to again before the barrier that orders those loads.
    #[test]
    fn facts_pass_through_a_block_without_barriers() {
        let mut k = kit();
        let (b0, b1, b2) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        let x = k.value(b0, 3, 10);
        let got_s = k.hand(b0, s, x);
        k.m.terminate(b0, Term::Br(b1));
        let one = k.m.i32(1);
        let y = k.m.bin(b1, Bin::Add, got_s, one);
        k.m.terminate(b1, Term::Br(b2));
        let z = k.value(b2, 5, 20);
        let got_a = k.hand(b2, a, z);
        let w = k.value(b2, 7, 30);
        let got_b = k.hand(b2, s, w);
        let sum = k.m.bin(b2, Bin::Add, got_a, got_b);
        k.out(b2, y, sum);
        k.m.terminate(b2, Term::Ret);
        assert_eq!(coalesced(k.m).0, 0);
    }

    /// A loop of `rounds` rounds whose body hands over two values of the
    /// round; `post`: a barrier after each hand-over's loads
    /// (`Lower::exchange_again`).
    fn looped(post: bool) -> (Module, usize) {
        let mut k = kit();
        let (entry, body, exit) = (k.m.new_block(), k.m.new_block(), k.m.new_block());
        let (a, s) = (k.slots("exchange0"), k.slots("exchange1"));
        k.m.terminate(entry, Term::Br(body));
        let round = k.m.phi(body, k.i32t);
        let t = k.tid(body);
        let x = k.m.bin(body, Bin::Add, t, round);
        let got_a = k.hand(body, a, x);
        if post {
            k.barrier(body, FULL);
        }
        let ten = k.m.i32(10);
        let y = k.m.bin(body, Bin::Mul, round, ten);
        let y = k.m.bin(body, Bin::Add, y, t);
        let got_b = k.hand(body, s, y);
        if post {
            k.barrier(body, FULL);
        }
        k.out(body, got_a, got_b);
        let one = k.m.i32(1);
        let next = k.m.bin(body, Bin::Add, round, one);
        let two = k.m.i32(2);
        let more = k.m.cmp(body, pred::IULT, next, two);
        k.m.terminate(body, Term::CondBr(more, body, exit));
        let zero = k.m.i32(0);
        k.m.set_phi(round, vec![(zero, entry), (next, body)]);
        k.m.terminate(exit, Term::Ret);
        (k.m, body)
    }

    /// In a loop, the second store may not go before the first barrier
    /// while the round before still loads its slots with no barrier after
    /// (the facts along the loop's way back); with a barrier after each
    /// hand-over's loads, the hand-overs meet at one and one barrier stays
    /// at the end of the round.
    #[test]
    fn a_loop_keeps_what_orders_one_round_after_the_other() {
        let (removed, m) = coalesced(looped(true).0);
        assert_eq!(removed, 2);
        assert_eq!(barriers(&m), 2);
    }

    /// The model sees a race: with the barrier at the end of the round left
    /// out by hand, a thread can store the next round's value before the
    /// other has loaded this round's.
    #[test]
    fn a_loop_without_post_barriers_keeps_both() {
        assert_eq!(coalesced(looped(false).0).0, 0);
    }

    #[test]
    fn the_model_sees_a_missing_barrier() {
        let (mut m, body) = looped(true);
        m.coalesce_barriers();
        let last = *m.blocks[body]
            .body
            .iter()
            .rev()
            .find(|&&i| matches!(&m.insts[i as usize].op, Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.barrier"))
            .unwrap();
        m.blocks[body].body.retain(|&i| i != last);
        assert!(outcomes(&m).len() > 1, "a race the model does not see");
    }

    /// Made-up programs of hand-overs in a loop of one or two rounds over
    /// three blocks (the second skipped in some rounds, the same way for
    /// every thread): of their own slots or a reused set, with a barrier
    /// after the loads or not, stores made of earlier results or not, the
    /// program's LDS, title reads and writes between. Each one that is
    /// exact as made (one result in every order, no hang) must stay so,
    /// with the same result.
    #[test]
    fn made_up_programs_end_as_they_did() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n)) as u32
        };
        let (mut tried, mut kept, mut removed) = (0, 0, 0);
        while tried < 200 {
            let mut k = kit();
            let looped = next(3) != 0;
            let entry = k.m.new_block();
            let (head, mid, tail, exit) =
                (k.m.new_block(), k.m.new_block(), k.m.new_block(), k.m.new_block());
            k.m.terminate(entry, Term::Br(head));
            let round = k.m.phi(head, k.i32t);
            let pool: Vec<V> = ["exchange0", "exchange1", "exchange2", "lockstep", "lds"]
                .iter()
                .map(|n| k.slots(n))
                .collect();
            let t = k.tid(head);
            let mut values = vec![k.m.bin(head, Bin::Add, t, round)];
            let mut outer = 0;
            for (b, n) in [(head, 1 + next(4)), (mid, next(3)), (tail, next(4))] {
                // What `mid` makes is not seen in `tail`.
                if b == tail {
                    values.truncate(outer);
                } else if b == mid {
                    outer = values.len();
                }
                for _ in 0..n {
                    let x = match next(4) {
                        0 => values[next(values.len() as u32) as usize],
                        1 => k.ballot(b, values[next(values.len() as u32) as usize]),
                        _ => k.value(b, 2 + next(7), next(50)),
                    };
                    match next(8) {
                        0 => {
                            let r = k.read(b, x);
                            values.push(r);
                        }
                        1 => k.out(b, x, x),
                        2 => {
                            let one = k.m.i32(1);
                            let y = k.m.bin(b, Bin::Add, x, one);
                            values.push(y);
                        }
                        _ => {
                            let slots = pool[next(pool.len() as u32) as usize];
                            let got = k.hand(b, slots, x);
                            values.push(got);
                            if next(3) == 0 {
                                k.barrier(b, FULL);
                            }
                        }
                    }
                }
                if b == head {
                    outer = values.len();
                }
            }
            let last = *values.last().unwrap();
            let first = values[values.len() / 2];
            k.out(tail, first, last);
            // The middle block runs in the rounds `skip` is not.
            let skip = k.m.i32(next(3));
            let runs = k.m.cmp(head, pred::NE, round, skip);
            k.m.terminate(head, Term::CondBr(runs, mid, tail));
            k.m.terminate(mid, Term::Br(tail));
            let one = k.m.i32(1);
            let next_round = k.m.bin(tail, Bin::Add, round, one);
            let rounds = k.m.i32(if looped { 2 } else { 1 });
            let more = k.m.cmp(tail, pred::IULT, next_round, rounds);
            k.m.terminate(tail, Term::CondBr(more, head, exit));
            let zero = k.m.i32(0);
            k.m.set_phi(round, vec![(zero, entry), (next_round, tail)]);
            k.m.terminate(exit, Term::Ret);
            tried += 1;
            let before = outcomes(&k.m);
            if before.len() != 1 || before.contains(&None) {
                continue;
            }
            kept += 1;
            let mut m = k.m;
            let (_, r) = m.coalesce_barriers();
            removed += r;
            assert_eq!(outcomes(&m), before, "program {tried}");
        }
        eprintln!("made-up programs: {tried} tried, {kept} exact, {removed} barriers left out");
        assert!(kept > 100 && removed > 50, "kept {kept}, removed {removed}");
    }
}
