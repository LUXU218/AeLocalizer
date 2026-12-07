//! Byte-for-byte behaviour of CPython 3 `difflib.SequenceMatcher` with
//! `autojunk=False` and no junk predicate, limited to the ratio we need.

fn longest_match(
    a: &[u8],
    b: &[u8],
    alo: usize,
    ahi: usize,
    blo: usize,
    bhi: usize,
) -> (usize, usize, usize) {
    let mut best_i = alo;
    let mut best_j = blo;
    let mut best_size = 0;
    let mut previous = vec![0usize; bhi.max(1)];
    let mut current = vec![0usize; bhi.max(1)];
    for (i, byte) in a.iter().enumerate().take(ahi).skip(alo) {
        current.fill(0);
        for j in blo..bhi {
            if *byte == b[j] {
                let size = if j > 0 { previous[j - 1] } else { 0 } + 1;
                current[j] = size;
                if size > best_size {
                    best_i = i + 1 - size;
                    best_j = j + 1 - size;
                    best_size = size;
                }
            }
        }
        std::mem::swap(&mut previous, &mut current);
    }
    (best_i, best_j, best_size)
}

fn matching_size(a: &[u8], b: &[u8], alo: usize, ahi: usize, blo: usize, bhi: usize) -> usize {
    let mut queue = vec![(alo, ahi, blo, bhi)];
    let mut total = 0;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, size) = longest_match(a, b, alo, ahi, blo, bhi);
        if size == 0 {
            continue;
        }
        total += size;
        if alo < i && blo < j {
            queue.push((alo, i, blo, j));
        }
        if i + size < ahi && j + size < bhi {
            queue.push((i + size, ahi, j + size, bhi));
        }
    }
    total
}

/// `difflib.SequenceMatcher(None, a, b, autojunk=False).ratio()`.
pub fn ratio(a: &[u8], b: &[u8]) -> f64 {
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    (2 * matching_size(a, b, 0, a.len(), 0, b.len())) as f64 / total as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_is_one() {
        assert_eq!(ratio(b"abc", b"abc"), 1.0);
        assert_eq!(ratio(b"", b""), 1.0);
    }

    #[test]
    fn empty_side_is_zero() {
        assert_eq!(ratio(b"abc", b""), 0.0);
    }

    #[test]
    fn matches_known_python_values() {
        assert_eq!(ratio(b"abcd", b"bcde"), 0.75);
        assert_eq!(ratio(b"abcd", b"abxd"), 0.75);
    }
}
