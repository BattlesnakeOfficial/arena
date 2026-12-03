//! Map-layer RNG: the operation-level contract and the RNG *source* model.
//!
//! The [`MapRng`] trait is the port of Go's `rules.Rand` interface (plus
//! `coin` and `index`, named forms of the two draw shapes the ported code
//! actually uses). Shared rule functions take `&mut dyn MapRng` so callers
//! can pass any `rand::Rng` (blanket impl) or the deterministic test
//! doubles below.
//!
//! [`MapRand`] is *how a map derives the RNG for each hook call* — the
//! model of Go's `Settings` rand/seed fields and `Settings.GetRand(turn)`.
//! It models the RNG source, not a stream: `Seeded(seed)` derives a fresh
//! `ChaCha8Rng` per call from `seed + turn` (arena's stream — a deliberate,
//! documented divergence from Go's `math/rand`, whose sequence is not
//! practical to reproduce bit-for-bit).
//!
//! # Stream preservation
//!
//! Every conversion from `gen_range`/`gen_bool`/`SliceRandom::shuffle` to
//! these ops preserves its byte stream exactly: `intn` samples at u32
//! width (the i32 sites it replaced), `coin` keeps `gen_bool(0.5)`,
//! `index` keeps usize `gen_range(0..n)`, and `shuffle` is rand 0.8's
//! exact Fisher–Yates `gen_index` loop. The pinned tests
//! (`initial_boards.json`, the royale hazard pin, the food goldens, the
//! prod-mode game fixtures) are the police for this.

use rand::Rng;
use rand::SeedableRng;

/// Port of Go's `rules.Rand`: the operation-level RNG contract.
///
/// The op set is one op per legacy stream shape — see the module docs
/// before adding another; a new op needs a stream-identity test proving
/// it samples identically to the call it replaces (or is genuinely new
/// functionality with no legacy stream).
pub trait MapRng {
    /// Uniform value in `[0, n)` (Go `Intn`). Panics when `n == 0`, like
    /// Go's `Intn` for `n <= 0`. Blanket impl samples at u32 width —
    /// same stream as the i32 `gen_range` calls it replaced.
    fn intn(&mut self, n: usize) -> usize;
    /// Uniform value in `[min, max]` inclusive (Go `Range`). Panics when
    /// `max < min`.
    fn range(&mut self, min: i32, max: i32) -> i32;
    /// Shuffle `n` items through `swap` (Go's `Shuffle(n, swap)`).
    /// Blanket impl is rand 0.8's exact `gen_index` Fisher–Yates loop.
    fn shuffle(&mut self, n: usize, swap: &mut dyn FnMut(usize, usize));
    /// The snake-placement coin (Go's `rand.Intn(2) == 0` in
    /// `PlaceSnakesFixed`): `true` = corners list first. Blanket impl
    /// keeps `gen_bool(0.5)` — same stream as the call it replaced.
    /// MinRand answers `true`, MaxRand `false`.
    fn coin(&mut self) -> bool;
    /// A uniform index into `n` items. Blanket impl is `gen_range(0..n)`
    /// over usize — same stream as the calls it replaced. MinRand
    /// answers 0, MaxRand `n − 1`.
    fn index(&mut self, n: usize) -> usize;
}

impl<R: Rng + ?Sized> MapRng for R {
    fn intn(&mut self, n: usize) -> usize {
        // Go's Intn contract: panics for n <= 0 (rand's gen_range panics
        // on the empty range 0..0). n is a board-cell count or list
        // length, far below u32::MAX; the debug_assert documents the
        // contract instead of paying a checked conversion per draw.
        debug_assert!(n <= u32::MAX as usize, "intn bound exceeds u32::MAX");
        self.gen_range(0..n as u32) as usize
    }
    fn range(&mut self, min: i32, max: i32) -> i32 {
        self.gen_range(min..=max)
    }
    fn shuffle(&mut self, n: usize, swap: &mut dyn FnMut(usize, usize)) {
        // rand 0.8's Shuffle, inline: the exact gen_index loop
        // SliceRandom::shuffle runs, so the stream is identical.
        for i in (1..n).rev() {
            swap(i, self.gen_range(0..(i as u32 + 1)) as usize);
        }
    }
    fn coin(&mut self) -> bool {
        self.gen_bool(0.5)
    }
    fn index(&mut self, n: usize) -> usize {
        self.gen_range(0..n)
    }
}

/// Shuffle a slice through [`MapRng::shuffle`] — the drop-in replacement
/// for `SliceRandom::shuffle` (identical stream, see the module docs).
pub fn shuffle_slice<T>(rng: &mut dyn MapRng, slice: &mut [T]) {
    let n = slice.len();
    rng.shuffle(n, &mut |i, j| {
        slice.swap(i, j);
    });
}

/// Go's `rules.MinRand` — every draw returns the minimum value, shuffle
/// is a no-op.
pub struct MinRand;

impl MapRng for MinRand {
    fn intn(&mut self, _n: usize) -> usize {
        0
    }
    fn range(&mut self, min: i32, _max: i32) -> i32 {
        min
    }
    fn shuffle(&mut self, _n: usize, _swap: &mut dyn FnMut(usize, usize)) {
        // no shuffling
    }
    fn coin(&mut self) -> bool {
        true
    }
    fn index(&mut self, _n: usize) -> usize {
        0
    }
}

/// Go's `rules.MaxRand` — every draw returns the maximum value, shuffle
/// rotates by one (Go's exact loop).
pub struct MaxRand;

impl MapRng for MaxRand {
    fn intn(&mut self, n: usize) -> usize {
        // Go's maxRand.Intn returns n − 1; for n == 0 that is −1, which
        // blows up at the use site — the usize subtraction panics
        // equivalently.
        n - 1
    }
    fn range(&mut self, _min: i32, max: i32) -> i32 {
        max
    }
    fn shuffle(&mut self, n: usize, swap: &mut dyn FnMut(usize, usize)) {
        // rotate by one element so every element is moved (Go's exact
        // loop)
        if n < 2 {
            return;
        }
        for i in 0..n - 2 {
            swap(i, i + 1);
        }
        swap(n - 2, n - 1);
    }
    fn coin(&mut self) -> bool {
        false
    }
    fn index(&mut self, n: usize) -> usize {
        n - 1
    }
}

/// How a map derives the RNG for each hook call — Go's `Settings` rand
/// and seed fields, and `Settings.GetRand(turn)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapRand {
    /// Go `WithSeed(seed)`: a fresh ChaCha8 stream per call, derived from
    /// `seed + turn`. Arena's stream, not Go's `math/rand` (the documented
    /// deliberate divergence).
    Seeded(u64),
    /// Go `WithRand(rules.MinRand)`.
    Min,
    /// Go `WithRand(rules.MaxRand)`.
    Max,
}

impl MapRand {
    /// Go's `Settings.GetRand(turn)`: the RNG a hook call at `turn` uses.
    pub fn rand_for(&self, turn: i32) -> Box<dyn MapRng> {
        match self {
            MapRand::Seeded(seed) => Box::new(rand_chacha::ChaCha8Rng::seed_from_u64(
                seed.wrapping_add(turn as u64),
            )),
            MapRand::Min => Box::new(MinRand),
            MapRand::Max => Box::new(MaxRand),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand_chacha::ChaCha8Rng;

    #[test]
    fn min_rand_semantics() {
        let mut rng = MinRand;
        assert_eq!(rng.intn(4), 0);
        assert_eq!(rng.intn(100), 0);
        assert_eq!(rng.range(3, 9), 3);
        assert_eq!(rng.range(-2, 2), -2);
        assert_eq!(rng.index(5), 0);
        assert!(rng.coin());

        // Shuffle leaves order untouched.
        let mut items = [1, 2, 3, 4, 5];
        shuffle_slice(&mut rng, &mut items);
        assert_eq!(items, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn max_rand_semantics() {
        let mut rng = MaxRand;
        assert_eq!(rng.intn(4), 3);
        assert_eq!(rng.intn(100), 99);
        assert_eq!(rng.range(3, 9), 9);
        assert_eq!(rng.range(-2, 2), 2);
        assert_eq!(rng.index(5), 4);
        assert!(!rng.coin());

        // Shuffle produces Go's rotate-by-one: assert against a
        // hand-rotated slice.
        let mut items = [1, 2, 3, 4, 5];
        shuffle_slice(&mut rng, &mut items);
        assert_eq!(items, [2, 3, 4, 5, 1]);
        // n < 2 is a no-op.
        let mut one = [7];
        shuffle_slice(&mut rng, &mut one);
        assert_eq!(one, [7]);
        let mut none: [i32; 0] = [];
        shuffle_slice(&mut rng, &mut none);
        assert_eq!(none, []);
    }

    /// Typed stream identities: with two identically seeded RNGs, each
    /// MapRng op samples identically to the legacy call it replaced.
    /// Each over 2000 draws.
    #[test]
    fn typed_stream_identities() {
        let k = 42u64;
        let mut a = ChaCha8Rng::seed_from_u64(k);
        let mut b = ChaCha8Rng::seed_from_u64(k);
        for _ in 0..2000 {
            assert_eq!(a.intn(4) as i32, b.gen_range(0..4i32));
        }

        let mut a = ChaCha8Rng::seed_from_u64(k);
        let mut b = ChaCha8Rng::seed_from_u64(k);
        for _ in 0..2000 {
            assert_eq!(a.intn(100) as i32, b.gen_range(0..100i32));
        }

        let mut a = ChaCha8Rng::seed_from_u64(k);
        let mut b = ChaCha8Rng::seed_from_u64(k);
        for _ in 0..2000 {
            assert_eq!(a.intn(8) as u32, b.gen_range(0..8u32));
        }

        let mut a = ChaCha8Rng::seed_from_u64(k);
        let mut b = ChaCha8Rng::seed_from_u64(k);
        for _ in 0..2000 {
            assert_eq!(a.coin(), b.gen_bool(0.5));
        }

        // index(n) == gen_range(0..n) over usize for several n.
        for n in [2usize, 4, 8, 11, 12, 16, 121] {
            let mut a = ChaCha8Rng::seed_from_u64(k);
            let mut b = ChaCha8Rng::seed_from_u64(k);
            for _ in 0..2000 {
                assert_eq!(a.index(n), b.gen_range(0..n), "n = {n}");
            }
        }
    }

    /// `shuffle_slice`'s permutation equals `SliceRandom::shuffle`'s on a
    /// twin stream: same swaps, same stream.
    #[test]
    fn shuffle_slice_matches_slice_random() {
        for n in [2usize, 3, 4, 8, 9, 16] {
            let mut a = StdRng::seed_from_u64(7);
            let mut b = StdRng::seed_from_u64(7);
            let mut left: Vec<usize> = (0..n).collect();
            let mut right: Vec<usize> = (0..n).collect();
            shuffle_slice(&mut a, &mut left);
            right.shuffle(&mut b);
            assert_eq!(left, right, "n = {n}");
        }
    }

    /// The negative control: usize and i32 `gen_range` sample differently
    /// on the same seed — the reason `intn` must sample at u32 width to
    /// replace the i32 sites. The pinned values are this environment's
    /// (rand 0.8 / current rustc); the invariant under test is the two
    /// rows differ, which the final `assert_ne!` carries.
    #[test]
    fn usize_gen_range_differs_from_i32() {
        let mut i32rng = ChaCha8Rng::seed_from_u64(123);
        let i32s: Vec<i32> = (0..10).map(|_| i32rng.gen_range(0..4i32)).collect();
        let mut usizerng = ChaCha8Rng::seed_from_u64(123);
        let usizes: Vec<i32> = (0..10)
            .map(|_| usizerng.gen_range(0..4usize) as i32)
            .collect();
        assert_eq!(i32s.as_slice(), &[3, 3, 0, 1, 1, 1, 2, 2, 3, 3]);
        assert_eq!(usizes.as_slice(), &[3, 1, 1, 2, 3, 0, 3, 2, 0, 2]);
        assert_ne!(i32s, usizes);
    }

    /// Go's `Intn` contract: `n == 0` panics.
    #[test]
    #[should_panic]
    fn intn_zero_panics() {
        let mut rng = StdRng::seed_from_u64(1);
        rng.intn(0);
    }

    /// Go's `Range` contract: `max < min` panics.
    #[test]
    #[should_panic]
    fn range_reversed_panics() {
        let mut rng = StdRng::seed_from_u64(1);
        rng.range(5, 4);
    }

    /// Go's maxRand.Intn with n == 0 is −1: the usize subtraction
    /// panics equivalently at the boundary.
    #[test]
    #[should_panic]
    fn max_rand_intn_zero_panics() {
        let mut rng = MaxRand;
        rng.intn(0);
    }

    /// `MapRand::Seeded` derives per-turn streams: same turn same stream,
    /// different turns different streams.
    #[test]
    fn map_rand_seeded_per_turn() {
        let r = MapRand::Seeded(100);
        let mut a = r.rand_for(3);
        let mut b = r.rand_for(3);
        for _ in 0..100 {
            assert_eq!(a.intn(100), b.intn(100));
        }

        let mut c = r.rand_for(4);
        let first: Vec<usize> = (0..10).map(|_| c.intn(100)).collect();
        let mut a = r.rand_for(3);
        let second: Vec<usize> = (0..10).map(|_| a.intn(100)).collect();
        assert_ne!(first, second);
    }

    /// The Seeded(0) + turn wrapping addition: a u64::MAX seed wraps
    /// instead of panicking (Go's int64 arithmetic wraps silently; here
    /// the explicit `wrapping_add` documents it).
    #[test]
    fn map_rand_seeded_wraps() {
        let r = MapRand::Seeded(u64::MAX);
        let _ = r.rand_for(1); // must not panic
    }
}
