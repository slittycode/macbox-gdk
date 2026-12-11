/// A deterministic generator, so every run builds the same copies.
pub(crate) struct Lcg(pub u64);

impl Lcg {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// Copies clustered as title memory, in `regions` distinct 256 MiB
/// regions below 2^40: 8 streaming buffers (64–256 MiB), 200 heaps
/// (1–16 MiB), 1,000 per-draw scratch areas (256 KiB–1 MiB), the rest
/// ring buffers (64–128 KiB), until `count`.
pub(crate) fn copies(count: usize, regions: u64, lcg: &mut Lcg) -> Vec<(u64, u64)> {
    let mut copies = Vec::with_capacity(count);
    let place = |lcg: &mut Lcg, len: u64| {
        let region = lcg.next() % regions;
        let pages = len.div_ceil(1 << 16);
        let start = (region << 28) + ((lcg.next() % (4096 - pages.min(4096))) << 16);
        (start, len)
    };
    for _ in 0..8 {
        let len = ((lcg.next() % 192) + 64) << 20;
        copies.push(place(lcg, len));
    }
    for _ in 0..200 {
        let len = ((lcg.next() % 15) + 1) << 20;
        copies.push(place(lcg, len));
    }
    for _ in 0..1_000 {
        let len = ((lcg.next() % 768) + 256) << 10;
        copies.push(place(lcg, len));
    }
    while copies.len() < count {
        let len = ((lcg.next() % 64) + 64) << 10;
        copies.push(place(lcg, len));
    }
    copies
}
