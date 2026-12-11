use super::world::Lcg;

/// The small copies a submission's title steps write into title memory:
/// few to 64 KiB, wherever the title's buffers sit in it.
pub(crate) fn windows(lcg: &mut Lcg, count: usize, regions: u64) -> Vec<(usize, usize)> {
    (0..count)
        .map(|_| {
            let at = (lcg.next() % (regions << 28)) as usize;
            let len = (((lcg.next() % 61) + 4) << 10) as usize;
            (at, at + len)
        })
        .collect()
}
