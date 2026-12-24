//! Decides which bytes to download next. No I/O happens here.
//!
//! Every byte of the file is in exactly one state on this machine: free,
//! claimed by a local span, or written. A piece is complete once all its bytes
//! are written and hashed. Spans are byte ranges so that the last few pieces
//! can still be shared between connections.

use std::collections::{BTreeMap, HashMap, HashSet};

pub type Hash = [u8; 32];

const MIB: u64 = 1024 * 1024;
const MAX_SPAN: u64 = 64 * MIB;
const MIN_SPAN: u64 = MIB;
/// Below this, opening another request costs more than it saves.
const MIN_STEAL: u64 = 256 * 1024;
/// How long a connection should spend on one span.
const SPAN_SECS: u64 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub id: u64,
    pub pos: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Front,
    Back,
}

#[derive(Default)]
struct PeerView {
    connected: bool,
    have: Vec<bool>,
    spans: Vec<(u64, u64)>,
}

pub struct Board {
    size: u64,
    piece: u64,
    slot: u8,
    crew: u8,
    /// Whether this machine needs the complete file for itself.
    want_full: bool,
    have: Vec<bool>,
    hash: Vec<Hash>,
    /// Slot of the machine that fetched the piece from the internet.
    origin: Vec<u8>,
    left: Vec<u64>,
    free: BTreeMap<u64, u64>,
    spans: BTreeMap<u64, (u64, u64)>,
    /// Spans whose connection has gone quiet.
    stalled: HashSet<u64>,
    /// Spans that repeat work another machine has claimed. See `race`.
    racing: HashSet<u64>,
    pulling: Vec<bool>,
    peers: HashMap<u8, PeerView>,
    have_count: usize,
    have_bytes: u64,
    next_id: u64,
    /// Recent bytes per second of a single connection.
    pace: u64,
}

/// Piece size for a file: small enough to resume cheaply, large enough that
/// even a very big file has a manageable number of pieces.
pub fn piece_size(size: u64) -> u64 {
    match size {
        s if s < 512 * MIB => MIB,
        s if s < 8192 * MIB => 4 * MIB,
        s if s < 65536 * MIB => 8 * MIB,
        _ => 16 * MIB,
    }
}

impl Board {
    pub fn new(size: u64, piece: u64, slot: u8, crew: u8, want_full: bool) -> Self {
        let n = size.div_ceil(piece) as usize;
        let mut b = Board {
            size,
            piece,
            slot,
            crew: crew.max(1),
            want_full,
            have: vec![false; n],
            hash: vec![[0; 32]; n],
            origin: vec![0; n],
            left: Vec::new(),
            free: BTreeMap::new(),
            spans: BTreeMap::new(),
            stalled: HashSet::new(),
            racing: HashSet::new(),
            pulling: vec![false; n],
            peers: HashMap::new(),
            have_count: 0,
            have_bytes: 0,
            next_id: 1,
            pace: 0,
        };
        b.left = (0..n).map(|p| b.piece_len(p)).collect();
        if size > 0 {
            b.free.insert(0, size);
        }
        b
    }

    pub fn pieces(&self) -> usize {
        self.have.len()
    }
    pub fn piece_range(&self, p: usize) -> (u64, u64) {
        let s = p as u64 * self.piece;
        (s, (s + self.piece).min(self.size))
    }
    pub fn piece_len(&self, p: usize) -> u64 {
        let (s, e) = self.piece_range(p);
        e - s
    }
    pub fn has(&self, p: usize) -> bool {
        self.have[p]
    }
    pub fn hash_of(&self, p: usize) -> Option<Hash> {
        self.have[p].then(|| self.hash[p])
    }
    pub fn origin_of(&self, p: usize) -> u8 {
        self.origin[p]
    }
    #[cfg(test)]
    pub fn have_count(&self) -> usize {
        self.have_count
    }
    pub fn have_bytes(&self) -> u64 {
        self.have_bytes
    }
    pub fn complete(&self) -> bool {
        self.have_count == self.have.len()
    }
    pub fn set_crew(&mut self, crew: u8) {
        self.crew = crew.max(1);
    }
    pub fn set_pace(&mut self, bytes_per_sec: u64) {
        self.pace = bytes_per_sec;
    }
    pub fn set_want_full(&mut self, v: bool) {
        self.want_full = v;
    }
    /// Ranges this machine claims, leaving out those that have stalled.
    pub fn spans(&self) -> Vec<(u64, u64)> {
        let live = |(id, _): &(&u64, _)| !self.stalled.contains(id) && !self.racing.contains(id);
        self.spans.iter().filter(live).map(|(_, &s)| s).filter(|(p, e)| p < e).collect()
    }

    /// Note that a connection has gone quiet, or that it is back. Others may
    /// take over a stalled span, here or on another machine.
    pub fn set_stalled(&mut self, id: u64, stalled: bool) {
        if stalled {
            self.stalled.insert(id);
        } else {
            self.stalled.remove(&id);
        }
    }

    /// Bytes written, including those in unfinished pieces.
    pub fn written_bytes(&self) -> u64 {
        self.size - self.left.iter().sum::<u64>()
    }

    /// Bytes on this machine by the slot that downloaded them.
    pub fn shares(&self) -> Vec<(u8, u64)> {
        let mut m = BTreeMap::new();
        for p in (0..self.have.len()).filter(|&p| self.have[p]) {
            *m.entry(self.origin[p]).or_insert(0) += self.piece_len(p);
        }
        m.into_iter().collect()
    }

    /// Every piece is on this machine or on a machine we are connected to.
    pub fn crew_complete(&self) -> bool {
        (0..self.have.len()).all(|p| self.have[p] || self.live_peer_has(p))
    }

    fn live_peer_has(&self, p: usize) -> bool {
        self.peers.values().any(|v| v.connected && v.have[p])
    }
    fn any_peer_has(&self, p: usize) -> bool {
        self.peers.values().any(|v| v.have[p])
    }

    // ---- free list -------------------------------------------------------

    fn free_add(&mut self, mut s: u64, mut e: u64) {
        if s >= e {
            return;
        }
        if let Some((&ps, &pe)) = self.free.range(..=s).next_back()
            && pe >= s
        {
            s = ps;
            e = e.max(pe);
            self.free.remove(&ps);
        }
        while let Some((&ns, &ne)) = self.free.range(s..=e).next() {
            e = e.max(ne);
            self.free.remove(&ns);
        }
        self.free.insert(s, e);
    }

    fn free_take(&mut self, s: u64, e: u64) {
        let hit: Vec<(u64, u64)> = self
            .free
            .range(..e)
            .rev()
            .take_while(|&(_, &fe)| fe > s)
            .map(|(&a, &b)| (a, b))
            .collect();
        for (a, b) in hit {
            self.free.remove(&a);
            if a < s {
                self.free.insert(a, s);
            }
            if b > e {
                self.free.insert(e, b);
            }
        }
    }

    /// Return bytes to the free list, leaving out pieces that are complete.
    fn give_back(&mut self, s: u64, e: u64) {
        let mut at = s;
        while at < e {
            let p = (at / self.piece) as usize;
            let stop = self.piece_range(p).1.min(e);
            if !self.have[p] {
                self.free_add(at, stop);
            }
            at = stop;
        }
    }

    // ---- choosing work ---------------------------------------------------

    /// Where this machine looks for work, best first.
    ///
    /// Machines share a region in pairs, one from each end. After its own
    /// region a machine moves to the part of the others that they will reach
    /// last, so machines that cannot talk overlap as late as possible.
    fn order(&self) -> Vec<(u64, u64, Dir)> {
        let crew = self.crew as u64;
        let regions = crew.div_ceil(2);
        let bound = |r: u64| -> u64 {
            let b = (self.size as u128 * (2 * r).min(crew) as u128 / crew as u128) as u64;
            if (2 * r) >= crew { self.size } else { b / self.piece * self.piece }
        };
        let mine = (self.slot as u64 / 2).min(regions - 1);
        let dir = if self.slot % 2 == 0 { Dir::Front } else { Dir::Back };
        let mut out = vec![(bound(mine), bound(mine + 1), dir)];
        for k in 1..regions {
            let r = (mine + k) % regions;
            let (s, e) = (bound(r), bound(r + 1));
            if 2 * r + 1 < crew {
                let mid = (s + (e - s) / 2) / self.piece * self.piece;
                let mid = mid.max(s);
                out.push((mid, e, Dir::Front));
                out.push((s, mid, Dir::Back));
            } else {
                out.push((s, e, Dir::Back));
            }
        }
        out
    }

    /// Free runs in `[rs, re)` that nobody else is handling.
    fn runs(&self, rs: u64, re: u64, loose: bool) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let start = self.free.range(..=rs).next_back().map_or(rs, |(&s, _)| s);
        for (&fs, &fe) in self.free.range(start..re) {
            let (mut at, stop) = (fs.max(rs), fe.min(re));
            while at < stop {
                let p = (at / self.piece) as usize;
                let (ps, pe) = self.piece_range(p);
                let upto = pe.min(stop);
                let taken = self.pulling[p]
                    || if loose { self.live_peer_has(p) } else { self.any_peer_has(p) }
                    || self.peers.values().any(|v| {
                        v.connected && v.spans.iter().any(|&(s, e)| s < pe && e > ps)
                    });
                if !taken {
                    match out.last_mut() {
                        Some(l) if l.1 == at => l.1 = upto,
                        _ => out.push((at, upto)),
                    }
                }
                at = upto;
            }
        }
        out
    }

    fn open(&mut self, s: u64, e: u64) -> Span {
        self.free_take(s, e);
        let id = self.next_id;
        self.next_id += 1;
        self.spans.insert(id, (s, e));
        Span { id, pos: s, end: e }
    }

    /// Claim the next range to download, or `None` if there is nothing useful
    /// to do right now.
    pub fn pick(&mut self, workers: usize) -> Option<Span> {
        let free: u64 = self.free.iter().map(|(s, e)| e - s).sum();
        // Machines that cannot talk must keep their unfinished ranges close
        // together, or they leave gaps that the other side downloads again.
        // A helper can be added at any time, so this holds from the start.
        let len = (free / (workers.max(1) as u64 * 2)).min(self.pace * SPAN_SECS).clamp(MIN_SPAN, MAX_SPAN);

        if let Some(s) = self.help_straggler(workers) {
            return Some(s);
        }
        // A piece that an absent machine has is only worth downloading again
        // once nothing else is left, and only if we need the whole file.
        for loose in [false, true] {
            if loose && !self.want_full {
                break;
            }
            for (rs, re, dir) in self.order() {
                let runs = self.runs(rs, re, loose);
                match dir {
                    Dir::Front => {
                        if let Some(&(s, e)) = runs.first() {
                            let stop = (s + len).div_ceil(self.piece) * self.piece;
                            return Some(self.open(s, e.min(stop)));
                        }
                    }
                    Dir::Back => {
                        if let Some(&(s, e)) = runs.last() {
                            let from = e.saturating_sub(len) / self.piece * self.piece;
                            return Some(self.open(s.max(from), e));
                        }
                    }
                }
            }
        }
        self.steal_local(false)
            .or_else(|| self.steal_remote())
            .or_else(|| self.race())
            .or_else(|| self.steal_local(true))
    }

    /// Take work from a connection that is far slower than the others.
    ///
    /// Spans are sized to take about equally long, so one that has outlasted
    /// two rounds of the others is lagging. Left alone it would keep a gap
    /// open that machines out of contact can only close by overlapping.
    fn help_straggler(&mut self, workers: usize) -> Option<Span> {
        let round = workers.max(1) as u64;
        let (&id, &(pos, end)) = self.spans.iter().find(|(_, (p, e))| p < e)?;
        let age = self.next_id - id;
        let from = if age > 3 * round {
            pos
        } else if age > 2 * round && end - pos >= 2 * MIN_STEAL {
            pos + (end - pos) / 2
        } else {
            return None;
        };
        Some(self.split(id, from))
    }

    /// Give the part of a span after `from` to a new connection.
    fn split(&mut self, id: u64, from: u64) -> Span {
        let (pos, end) = self.spans[&id];
        self.spans.insert(id, (pos, from));
        let s = self.open(from, end);
        if self.racing.contains(&id) {
            self.racing.insert(s.id);
        }
        s
    }

    /// Download a piece that a connected machine is still working on.
    ///
    /// This happens only when nothing else is left, so the choice is between
    /// this and idling. Whichever copy arrives first is used. The other
    /// machine is not told, so it carries on. Helpers do not do this, since
    /// it would spend their data on pieces they do not need.
    fn race(&mut self) -> Option<Span> {
        if !self.want_full {
            return None;
        }
        let open = |s: u64| {
            let p = (s / self.piece) as usize;
            !self.pulling[p] && !self.live_peer_has(p)
        };
        let (&s, &e) = self.free.iter().find(|(s, _)| open(**s))?;
        let stop = self.piece_range((s / self.piece) as usize).1;
        let span = self.open(s, e.min(stop));
        self.racing.insert(span.id);
        Some(span)
    }

    /// Take over a stalled span, or the back half of the largest one. Looks
    /// only at spans that are racing or only at those that are not.
    fn steal_local(&mut self, racing: bool) -> Option<Span> {
        let spans = || self.spans.iter().filter(|(id, (p, e))| p < e && self.racing.contains(id) == racing);
        if let Some((&id, &(pos, _))) = spans().find(|(id, _)| self.stalled.contains(id)) {
            return Some(self.split(id, pos));
        }
        let (&id, &(pos, end)) = spans().max_by_key(|(_, (p, e))| e - p)?;
        if end - pos < 2 * MIN_STEAL {
            return None;
        }
        Some(self.split(id, pos + (end - pos) / 2))
    }

    /// Take the back half of a connected machine's largest span. It learns
    /// about this from our next announcement and stops early. Only whole
    /// pieces move, because a piece split across machines is useless to both.
    fn steal_remote(&mut self) -> Option<Span> {
        let (pos, end) = self
            .peers
            .values()
            .filter(|v| v.connected)
            .flat_map(|v| v.spans.iter().copied())
            .max_by_key(|(p, e)| e.saturating_sub(*p))?;
        let first = pos / self.piece + 1;
        let last = end.div_ceil(self.piece);
        if last <= first {
            return None;
        }
        let from = (first + (last - first) / 2) * self.piece;
        let run = self.free.range(..=from).next_back().map(|(&s, &e)| (s, e));
        match run {
            Some((_, fe)) if fe > from && from < end && !self.live_peer_has((from / self.piece) as usize) => {
                Some(self.open(from, end.min(fe)))
            }
            _ => None,
        }
    }

    // ---- progress of local spans -----------------------------------------

    /// Take up to `len` bytes at the head of a span. Returns the offset and
    /// how many bytes may be written; less than asked means the span was cut.
    pub fn reserve(&mut self, id: u64, len: u64) -> (u64, u64) {
        match self.spans.get_mut(&id) {
            Some((pos, end)) => {
                let at = *pos;
                let n = len.min(end.saturating_sub(at));
                *pos += n;
                (at, n)
            }
            None => (0, 0),
        }
    }

    pub fn span_open(&self, id: u64) -> bool {
        self.spans.get(&id).is_some_and(|(p, e)| p < e)
    }

    /// Record written bytes. Returns the pieces that are now ready to hash.
    pub fn wrote(&mut self, at: u64, len: u64) -> Vec<usize> {
        let mut ready = Vec::new();
        let (mut s, e) = (at, at + len);
        while s < e {
            let p = (s / self.piece) as usize;
            let stop = self.piece_range(p).1.min(e);
            if !self.have[p] {
                self.left[p] -= stop - s;
                if self.left[p] == 0 {
                    ready.push(p);
                }
            }
            s = stop;
        }
        ready
    }

    /// Finish with a span. Bytes it did not reach become free again.
    pub fn close(&mut self, id: u64) {
        self.stalled.remove(&id);
        self.racing.remove(&id);
        if let Some((pos, end)) = self.spans.remove(&id) {
            self.give_back(pos, end);
        }
    }

    /// Record a verified piece. `origin` is the slot that downloaded it.
    pub fn complete_piece(&mut self, p: usize, hash: Hash, origin: u8) {
        self.pulling[p] = false;
        if self.have[p] {
            return;
        }
        let (s, e) = self.piece_range(p);
        self.have[p] = true;
        self.hash[p] = hash;
        self.origin[p] = origin;
        self.left[p] = 0;
        self.have_count += 1;
        self.have_bytes += e - s;
        self.free_take(s, e);
        self.cut_spans(|q| q == p, true);
    }

    /// End local spans at the first piece matching `skip`, freeing the rest.
    /// `current` says whether that includes the piece being downloaded now.
    fn cut_spans(&mut self, skip: impl Fn(usize) -> bool, current: bool) {
        let ids: Vec<u64> = self.spans.keys().copied().collect();
        for id in ids {
            let (pos, end) = self.spans[&id];
            if pos >= end {
                continue;
            }
            let first = (pos / self.piece) as usize;
            let last = ((end - 1) / self.piece) as usize;
            let hit = (first..=last).find(|&p| skip(p) && (p > first || current));
            if let Some(p) = hit {
                let stop = self.piece_range(p).0.max(pos);
                self.spans.insert(id, (pos, stop));
                self.give_back(stop, end);
            }
        }
    }

    // ---- other machines --------------------------------------------------

    fn peer(&mut self, slot: u8) -> &mut PeerView {
        let n = self.have.len();
        self.peers.entry(slot).or_insert_with(|| PeerView { have: vec![false; n], ..Default::default() })
    }

    pub fn peer_joined(&mut self, slot: u8) {
        self.peer(slot).connected = true;
    }

    pub fn peer_left(&mut self, slot: u8) {
        let v = self.peer(slot);
        v.connected = false;
        v.spans.clear();
    }

    /// Record pieces another machine has. Fails with the piece number if our
    /// copy of that piece differs, which means the sources are not the same.
    pub fn peer_has(&mut self, slot: u8, pieces: &[(usize, Hash)]) -> Result<(), usize> {
        for (p, h) in pieces {
            if *p >= self.have.len() {
                continue;
            }
            if self.have[*p] && self.hash[*p] != *h {
                return Err(*p);
            }
            self.peer(slot).have[*p] = true;
        }
        // Copying from a connected machine beats finishing the download.
        let v = self.peer(slot);
        let (theirs, live) = (v.have.clone(), v.connected);
        self.cut_spans(|p| theirs[p], live);
        Ok(())
    }

    /// Another machine turned out not to have a usable copy of a piece.
    pub fn peer_lost(&mut self, slot: u8, p: usize) {
        self.peer(slot).have[p] = false;
        self.pulling[p] = false;
    }

    /// Record what another machine is downloading and settle any overlap.
    /// Both sides apply the same rule: whoever started further back gives way
    /// at the point where the other began, and ties go to the lower slot.
    pub fn peer_spans(&mut self, slot: u8, theirs: Vec<(u64, u64)>) {
        let ids: Vec<u64> = self.spans.keys().copied().collect();
        for id in ids.into_iter().filter(|id| !self.racing.contains(id)).collect::<Vec<_>>() {
            let (pos, end) = self.spans[&id];
            let mut stop = end;
            for &(rp, re) in &theirs {
                if rp >= stop || re <= pos || pos >= stop {
                    continue;
                }
                let (mine, other) = (pos / self.piece, rp / self.piece);
                if other > mine {
                    stop = stop.min(other * self.piece);
                } else if other == mine && slot < self.slot {
                    stop = pos;
                }
            }
            if stop < end {
                self.spans.insert(id, (pos, stop));
                self.give_back(stop, end);
            }
        }
        self.peer(slot).spans = theirs;
    }

    /// Choose a piece to copy from a connected machine.
    pub fn pull(&mut self, slot: u8) -> Option<usize> {
        if !self.want_full {
            return None;
        }
        let v = self.peers.get(&slot).filter(|v| v.connected)?;
        let busy = |p: usize| {
            let (ps, pe) = self.piece_range(p);
            self.spans.values().any(|&(s, e)| s < e && s < pe && e > ps)
        };
        let open = |p: &usize| v.have[*p] && !self.have[*p] && !self.pulling[*p] && self.left[*p] > 0;
        let p = (0..self.have.len()).filter(open).find(|&p| !busy(p))?;
        self.pulling[p] = true;
        Some(p)
    }

    pub fn pull_failed(&mut self, p: usize) {
        self.pulling[p] = false;
    }

    /// Condense the piece map into `cells` characters for display: `.` is
    /// missing, `*` is in progress, and `0`.. is the slot that fetched it.
    pub fn map(&self, cells: usize) -> String {
        let n = self.have.len();
        let cells = cells.min(n).max(1);
        let active: Vec<(usize, usize)> = self
            .spans()
            .iter()
            .map(|&(s, _)| ((s / self.piece) as usize, (s / self.piece) as usize))
            .collect();
        (0..cells)
            .map(|c| {
                let (a, b) = (c * n / cells, ((c + 1) * n / cells).max(c * n / cells + 1).min(n));
                if active.iter().any(|&(s, e)| s < b && e >= a) || (a..b).any(|p| self.pulling[p]) {
                    '*'
                } else {
                    let got = (a..b).filter(|&p| self.have[p]).count();
                    if got * 2 < (b - a) || got == 0 {
                        '.'
                    } else {
                        let p = (a..b).find(|&p| self.have[p]).unwrap();
                        (b'0' + self.origin[p].min(9)) as char
                    }
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(p: usize) -> Hash {
        *blake3::hash(&p.to_le_bytes()).as_bytes()
    }

    /// Free, claimed and written bytes must always add up to the whole file.
    fn check(b: &Board) {
        let mut prev = 0;
        for (&s, &e) in &b.free {
            assert!(s < e && s >= prev, "free list out of order");
            prev = e;
            for p in (s / b.piece) as usize..=((e - 1) / b.piece) as usize {
                assert!(!b.have[p], "piece {p} is complete but also free");
            }
        }
        let mut claims: Vec<(u64, u64)> = b.spans.values().copied().filter(|(p, e)| p < e).collect();
        claims.extend(b.free.iter().map(|(&s, &e)| (s, e)));
        claims.sort();
        for w in claims.windows(2) {
            assert!(w[0].1 <= w[1].0, "overlapping claims {w:?}");
        }
    }

    /// Download `len` bytes of a span the way a worker does.
    fn step(b: &mut Board, s: &Span, len: u64) -> bool {
        let (at, n) = b.reserve(s.id, len);
        for p in b.wrote(at, n) {
            b.complete_piece(p, h(p), b.slot);
        }
        if !b.span_open(s.id) {
            b.close(s.id);
            return false;
        }
        true
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// One machine with `speed` bytes per tick spread over its connections.
    struct Sim {
        b: Board,
        work: Vec<Option<Span>>,
        speed: u64,
        fetched: u64,
        /// Makes the first connection this many times slower.
        lag: u64,
    }
    impl Sim {
        fn new(size: u64, piece: u64, slot: u8, crew: u8, speed: u64) -> Self {
            Sim { b: Board::new(size, piece, slot, crew, true), work: vec![None; 4], speed, fetched: 0, lag: 1 }
        }
        fn tick(&mut self, rng: &mut Rng) {
            self.b.set_pace(self.speed / self.work.len() as u64);
            for i in 0..self.work.len() {
                if self.work[i].is_none() {
                    self.work[i] = self.b.pick(self.work.len());
                }
                if let Some(s) = self.work[i] {
                    let n = self.speed / self.work.len() as u64;
                    let n = (n / 2 + rng.next(n + 1)) / if i == 0 { self.lag } else { 1 };
                    let before = self.b.written_bytes();
                    if !step(&mut self.b, &s, n) {
                        self.work[i] = None;
                    }
                    self.fetched += self.b.written_bytes() - before;
                }
            }
            check(&self.b);
        }
    }

    fn union_complete(sims: &[Sim]) -> bool {
        (0..sims[0].b.pieces()).all(|p| sims.iter().any(|s| s.b.has(p)))
    }

    #[test]
    fn one_machine_finishes_with_no_waste() {
        let mut rng = Rng(7);
        let size = 100 * MIB + 12345;
        let mut s = Sim::new(size, MIB, 0, 1, 2 * MIB);
        for _ in 0..1000 {
            s.tick(&mut rng);
            if s.b.complete() {
                break;
            }
        }
        assert!(s.b.complete());
        assert_eq!(s.fetched, size);
        assert_eq!(s.b.have_bytes(), size);
    }

    #[test]
    fn two_machines_out_of_contact_barely_overlap() {
        for (fast, slow) in [(4, 4), (8, 2), (8, 1)] {
            let mut rng = Rng(99);
            let size = 400 * MIB + 777;
            let mut sims = [Sim::new(size, MIB, 0, 2, fast * MIB), Sim::new(size, MIB, 1, 2, slow * MIB)];
            let mut ticks = 0;
            while !union_complete(&sims) {
                sims.iter_mut().for_each(|s| s.tick(&mut rng));
                ticks += 1;
                assert!(ticks < 5000);
            }
            let ideal = size / ((fast + slow) * MIB);
            assert!(ticks as f64 <= ideal as f64 * 1.15 + 3.0, "{fast}/{slow}: {ticks} ticks, ideal {ideal}");
        }
    }

    #[test]
    fn a_slow_connection_does_not_hold_up_the_merge() {
        let mut rng = Rng(8);
        let size = 400 * MIB;
        let mut sims = [Sim::new(size, MIB, 0, 2, 4 * MIB), Sim::new(size, MIB, 1, 2, 4 * MIB)];
        sims.iter_mut().for_each(|s| s.lag = 30);
        let mut ticks = 0;
        while !union_complete(&sims) {
            sims.iter_mut().for_each(|s| s.tick(&mut rng));
            ticks += 1;
            assert!(ticks < 5000);
        }
        // Three of four connections work, so 50 ticks would be 67.
        assert!(ticks <= 80, "{ticks} ticks, ideal 67");
    }

    #[test]
    fn larger_crews_out_of_contact_share_the_work() {
        for crew in 3..=6u8 {
            let mut rng = Rng(5 + crew as u64);
            let size = 600 * MIB;
            let mut sims: Vec<Sim> = (0..crew).map(|i| Sim::new(size, MIB, i, crew, 4 * MIB)).collect();
            let mut ticks = 0;
            while !union_complete(&sims) {
                sims.iter_mut().for_each(|s| s.tick(&mut rng));
                ticks += 1;
                assert!(ticks < 5000);
            }
            let ideal = size / (crew as u64 * 4 * MIB);
            assert!(ticks as f64 <= ideal as f64 * 1.35 + 3.0, "crew {crew}: {ticks} ticks, ideal {ideal}");
        }
    }

    /// Exchange have-lists, spans and pieces as the link would.
    fn sync(sims: &mut [Sim], pull: usize) {
        for i in 0..sims.len() {
            for j in 0..sims.len() {
                if i == j {
                    continue;
                }
                let have: Vec<(usize, Hash)> =
                    (0..sims[j].b.pieces()).filter_map(|p| sims[j].b.hash_of(p).map(|x| (p, x))).collect();
                let spans = sims[j].b.spans();
                let sj = sims[j].b.slot;
                sims[i].b.peer_joined(sj);
                sims[i].b.peer_has(sj, &have).unwrap();
                sims[i].b.peer_spans(sj, spans);
                check(&sims[i].b);
                for _ in 0..pull {
                    let Some(p) = sims[i].b.pull(sj) else { break };
                    let o = sims[j].b.origin_of(p);
                    sims[i].b.complete_piece(p, h(p), o);
                    check(&sims[i].b);
                }
            }
        }
    }

    #[test]
    fn a_late_helper_still_splits_the_work() {
        let mut rng = Rng(3);
        let size = 400 * MIB;
        let mut lead = Sim::new(size, MIB, 0, 1, 4 * MIB);
        (0..20).for_each(|_| lead.tick(&mut rng));
        lead.b.set_crew(2);
        let mut sims = [lead, Sim::new(size, MIB, 1, 2, 4 * MIB)];
        let mut ticks = 0;
        while !union_complete(&sims) {
            sims.iter_mut().for_each(|s| s.tick(&mut rng));
            ticks += 1;
        }
        assert!(ticks <= 47, "{ticks} ticks, ideal 40");
    }

    #[test]
    fn meeting_halfway_finishes_without_repeating_work() {
        for meet in [0, 3, 20, 45] {
            let mut rng = Rng(1234 + meet);
            let size = 300 * MIB + 5;
            let mut sims = [Sim::new(size, MIB, 0, 2, 4 * MIB), Sim::new(size, MIB, 1, 2, 2 * MIB)];
            let mut ticks = 0;
            while !sims.iter().all(|s| s.b.complete()) {
                sims.iter_mut().for_each(|s| s.tick(&mut rng));
                if ticks >= meet {
                    sync(&mut sims, 16);
                }
                ticks += 1;
                assert!(ticks < 2000, "stuck after meeting at {meet}");
            }
            let fetched: u64 = sims.iter().map(|s| s.fetched).sum();
            let waste = fetched.saturating_sub(size) as f64 / size as f64;
            assert!(waste < 0.06, "met at {meet}: {:.1}% downloaded twice", waste * 100.0);
        }
    }

    #[test]
    fn failed_and_cut_requests_lose_nothing() {
        let mut rng = Rng(42);
        let mut b = Board::new(50 * MIB + 9, MIB, 0, 1, true);
        let mut open: Vec<Span> = Vec::new();
        for _ in 0..200_000 {
            if open.len() < 6
                && let Some(s) = b.pick(6)
            {
                open.push(s);
            }
            if open.is_empty() {
                break;
            }
            let i = rng.next(open.len() as u64) as usize;
            if rng.next(10) == 0 {
                b.close(open.swap_remove(i).id);
            } else if !step(&mut b, &open[i].clone(), rng.next(600_000) + 1) {
                open.swap_remove(i);
            }
            check(&b);
        }
        assert!(b.complete());
    }

    #[test]
    fn helper_skips_what_the_lead_already_has() {
        let mut b = Board::new(10 * MIB, MIB, 1, 2, false);
        b.peer_joined(0);
        let have: Vec<(usize, Hash)> = (0..10).map(|p| (p, h(p))).collect();
        b.peer_has(0, &have).unwrap();
        assert!(b.pick(4).is_none());
        b.peer_left(0);
        assert!(b.pick(4).is_none(), "a helper must not spend mobile data on pieces the lead has");
    }

    #[test]
    fn different_data_for_the_same_piece_is_reported() {
        let mut b = Board::new(4 * MIB, MIB, 0, 2, true);
        b.complete_piece(2, h(2), 0);
        assert_eq!(b.peer_has(1, &[(2, h(3))]), Err(2));
    }

    #[test]
    fn the_last_claimed_pieces_are_raced() {
        let claimed = vec![(0, MIB), (MIB + 500, 2 * MIB)];
        let mut lead = Board::new(2 * MIB, MIB, 0, 2, true);
        lead.peer_joined(1);
        lead.peer_spans(1, claimed.clone());
        let (a, b) = (lead.pick(8).unwrap(), lead.pick(8).unwrap());
        assert_eq!([(a.pos, a.end), (b.pos, b.end)], [(0, MIB), (MIB, 2 * MIB)]);
        assert!(lead.spans().is_empty(), "the helper must not be told to stop");
        lead.peer_spans(1, claimed.clone());
        assert!(lead.span_open(a.id), "nor should the lead");
        lead.peer_has(1, &[(0, h(0))]).unwrap();
        assert!(!lead.span_open(a.id), "copying is faster now");
        lead.close(a.id);
        assert_eq!(lead.pull(1), Some(0));
        check(&lead);

        let mut helper = Board::new(2 * MIB, MIB, 1, 2, false);
        helper.peer_joined(0);
        helper.peer_spans(0, claimed);
        assert!(helper.pick(8).is_none());
    }

    #[test]
    fn a_stalled_connection_is_replaced() {
        let mut b = Board::new(MIB, MIB, 0, 1, true);
        let s = b.pick(2).unwrap();
        while b.pick(2).is_some() {} // too small to split any further
        b.reserve(s.id, 1000);
        assert!(b.pick(2).is_none());
        b.set_stalled(s.id, true);
        let t = b.pick(2).unwrap();
        assert_eq!(t.pos, 1000);
        assert_eq!(b.reserve(s.id, 5000).1, 0, "the old connection must stop");
        b.close(s.id);
        check(&b);
    }

    #[test]
    fn a_piece_the_other_machine_lost_is_downloaded() {
        let mut b = Board::new(3 * MIB, MIB, 0, 2, true);
        b.peer_joined(1);
        b.peer_has(1, &[(0, h(0)), (1, h(1)), (2, h(2))]).unwrap();
        assert!(b.pick(4).is_none(), "everything can be copied");
        assert_eq!(b.pull(1), Some(0));
        b.peer_lost(1, 0);
        assert_eq!(b.pick(4).map(|s| (s.pos, s.end)), Some((0, MIB)));
        assert_eq!(b.pull(1), Some(1));
    }

    #[test]
    fn a_piece_in_progress_is_dropped_once_it_can_be_copied() {
        let mut b = Board::new(4 * MIB, MIB, 0, 1, true);
        let s = b.pick(1).unwrap();
        let (at, n) = b.reserve(s.id, 1000);
        b.wrote(at, n);
        b.peer_joined(1);
        b.peer_has(1, &[(0, h(0))]).unwrap();
        check(&b);
        assert!(!b.span_open(s.id));
        b.close(s.id);
        assert_eq!(b.pull(1), Some(0));
    }

    #[test]
    fn tiny_and_exact_sizes() {
        for size in [1, MIB - 1, MIB, MIB + 1, 5 * MIB] {
            let mut b = Board::new(size, MIB, 0, 1, true);
            while let Some(s) = b.pick(8) {
                while step(&mut b, &s, 300_000) {}
            }
            assert!(b.complete(), "size {size}");
        }
    }
}
